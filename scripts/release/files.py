#!/usr/bin/env python3
"""Makes the files of a release: what the server is made of (CycloneDX), how to start its
image, and their checksums. Needs no network. The same commit always gives the same files."""

import argparse
import hashlib
import json
import re
import subprocess
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SERVER = "anvay-api"
IMAGE = "ghcr.io/nyastech/anvaydb"
TARGETS = {"amd64": "x86_64-unknown-linux-gnu", "arm64": "aarch64-unknown-linux-gnu"}
# Libraries in other languages, which these packages bring and compile.
BUNDLED = {"librocksdb-sys": "rocksdb", "zstd-sys": "zstd", "lz4-sys": "lz4", "libz-sys": "zlib", "bzip2-sys": "bzip2"}


def workspace_version(root: Path = ROOT) -> str:
    return tomllib.loads((root / "Cargo.toml").read_text())["workspace"]["package"]["version"]


def problem_in_tag(tag: str, version: str) -> str | None:
    return None if tag == f"v{version}" else f"the tag {tag} is not v{version}, the version in Cargo.toml"


def metadata(target: str) -> dict:
    command = ["cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", target]
    return json.loads(subprocess.check_output(command, cwd=ROOT))


def checksums(lock: str) -> dict[tuple[str, str], str]:
    packages = tomllib.loads(lock)["package"]
    return {(p["name"], p["version"]): p["checksum"] for p in packages if "checksum" in p}


def built(target: str) -> set[tuple[str, str]]:
    """The packages that the server is linked with, as its image is built. The metadata has
    more, since it joins the features that any member of the workspace asks for."""
    tree = subprocess.check_output(
        ["cargo", "tree", "--locked", "-p", SERVER, "-e", "normal,no-proc-macro", "--target", target,
         "--prefix", "none", "--format", "{p}"], cwd=ROOT, text=True,
    )
    return {(name, version.removeprefix("v")) for name, version, *_ in map(str.split, filter(None, tree.splitlines()))}


def linked(meta: dict, parts: set[tuple[str, str]]) -> dict[str, list[str]]:
    """Each of these packages, with those of them that it uses itself."""
    ids = {package["id"] for package in meta["packages"] if (package["name"], package["version"]) in parts}
    if len(ids) != len(parts):
        raise SystemExit("[ERROR] cargo tree and cargo metadata do not name the same packages")
    is_used = lambda dep: dep["pkg"] in ids and any(kind["kind"] is None for kind in dep["dep_kinds"])
    return {
        node["id"]: sorted(dep["pkg"] for dep in node["deps"] if is_used(dep))
        for node in meta["resolve"]["nodes"] if node["id"] in ids
    }


def bundled(name: str, version: str) -> dict | None:
    """`0.19.0+11.8.1` and `2.0.16+zstd.1.5.7` name the version of what is inside."""
    if name not in BUNDLED or not (inside := re.search(r"\+(?:[a-z]+\.)?(\d+(?:\.\d+)+)$", version)):
        return None
    library = BUNDLED[name]
    ref = f"pkg:generic/{library}@{inside[1]}"
    return {"type": "library", "bom-ref": ref, "name": library, "version": inside[1], "purl": ref}


def sbom(target: str, sums: dict, base: str) -> dict:
    meta = metadata(target)
    packages = {package["id"]: package for package in meta["packages"]}
    ref = lambda each: f"pkg:cargo/{packages[each]['name']}@{packages[each]['version']}"
    components, dependencies, root = [], [], None
    for each, uses in linked(meta, built(target)).items():
        package = packages[each]
        name, version = package["name"], package["version"]
        component = {"type": "library", "bom-ref": ref(each), "name": name, "version": version, "purl": ref(each)}
        # The old way to write "or" is not a valid SPDX expression.
        component["licenses"] = [{"expression": (package["license"] or "NOASSERTION").replace("/", " OR ")}]
        if checksum := sums.get((name, version)):
            component["hashes"] = [{"alg": "SHA-256", "content": checksum}]
        needs = [ref(use) for use in uses]
        if inside := bundled(name, version):
            components.append(inside)
            needs.append(inside["bom-ref"])
        dependencies.append({"ref": ref(each), "dependsOn": sorted(needs)})
        if name == SERVER and root is None:
            root = component | {"type": "application"}
        else:
            components.append(component)
    image, digest = base.split("@")
    components.append({"type": "container", "bom-ref": base, "name": image, "version": digest})
    return {
        "bomFormat": "CycloneDX", "specVersion": "1.6", "version": 1,
        "metadata": {"component": root, "properties": [{"name": "anvaydb:target", "value": target}]},
        "components": sorted(components, key=lambda component: component["bom-ref"]),
        "dependencies": sorted(dependencies, key=lambda dependency: dependency["ref"]),
    }


def base_image(dockerfile: str) -> str:
    """What the last stage starts from."""
    return re.findall(r"^FROM (\S+@sha256:[0-9a-f]{64})", dockerfile, re.MULTILINE)[-1]


def compose(text: str, image: str) -> str:
    """The demo of the repository, but with the released image instead of a build."""
    released, count = re.subn(r"    build: \.\n    image: \S+\n", f"    image: {image}\n", text)
    if count != 1:
        raise SystemExit("[ERROR] compose.yaml does not name its image as expected")
    return released.replace("docker compose up --build --wait", "docker compose up --wait")


def write(output: Path, image: str) -> None:
    output.mkdir(parents=True)
    sums = checksums((ROOT / "Cargo.lock").read_text())
    base = base_image((ROOT / "Dockerfile").read_text())
    files = {"compose.yaml": compose((ROOT / "compose.yaml").read_text(), image), "image.txt": image + "\n"}
    for name, target in TARGETS.items():
        files[f"sbom-{name}.cdx.json"] = json.dumps(sbom(target, sums, base), indent=1) + "\n"
    for name, text in files.items():
        (output / name).write_text(text)
    lines = (f"{hashlib.sha256(files[name].encode()).hexdigest()}  {name}\n" for name in sorted(files))
    (output / "SHA256SUMS").write_text("".join(lines))


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--digest", help="of the image, such as sha256:0123")
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    if problem := problem_in_tag(args.tag, workspace_version()):
        print(f"[ERROR] {problem}", file=sys.stderr)
        return 1
    if args.output is None:
        return 0
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", args.digest or ""):
        parser.error("--output needs the --digest of the image")
    write(args.output, f"{IMAGE}@{args.digest}")
    return 0


if __name__ == "__main__":
    sys.exit(main())

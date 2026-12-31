#!/usr/bin/env python3
"""Makes the files of a release: the server as a program, what it is made of (CycloneDX), how to
start its image, and their checksums. Cargo may have to download the packages first. The same
commit, image and programs always give the same files."""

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
BUNDLED = {"aws-lc-sys": "aws-lc", "librocksdb-sys": "rocksdb", "lz4-sys": "lz4", "zstd-sys": "zstd"}
# These use `links` only so that there is one version of them.
ONLY_RUST = {"aws-lc-rs", "rayon-core"}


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


def bundled(package: dict) -> dict | None:
    """The library in another language that this package compiles. Each package that links one
    has to say so in `links`, so a new one cannot be missed."""
    name, version = package["name"], package["version"]
    if package["links"] is None or name in ONLY_RUST:
        return None
    if name == "aws-lc-sys":
        # Its own version says nothing about the library.
        header = Path(package["manifest_path"]).parent / "aws-lc/include/openssl/base.h"
        inside = re.search(r'AWSLC_VERSION_NUMBER_STRING\s+"([\d.]+)"', header.read_text())
    else:
        # `0.19.0+11.8.1`, `2.2.1+zstd.1.6.0` and `1.11.1+lz4-1.10.0`.
        inside = re.search(r"\+(?:[a-z0-9]+[.-])?(\d+\.\d+\.\d+)$", version)
    if name not in BUNDLED or not inside:
        raise SystemExit(f"[ERROR] it is not known which library {name} {version} brings")
    ref = f"pkg:generic/{BUNDLED[name]}@{inside[1]}"
    return {"type": "library", "bom-ref": ref, "name": BUNDLED[name], "version": inside[1], "purl": ref}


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
        if inside := bundled(package):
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


def programs(folder: Path) -> dict[str, bytes]:
    """The server for each kind of processor. One that is missing or was exchanged is an error."""
    # From the header of each: 64 bits, lowest byte first, and the number of the processor.
    machines = {"amd64": 62, "arm64": 183}
    found = {}
    for name in TARGETS:
        content = (folder / f"anvaydb-linux-{name}").read_bytes()
        if content[:6] != b"\x7fELF\x02\x01" or int.from_bytes(content[18:20], "little") != machines[name]:
            raise SystemExit(f"[ERROR] anvaydb-linux-{name} is not a program for {name}")
        found[f"anvaydb-linux-{name}"] = content
    return found


def write(output: Path, image: str, built_programs: Path) -> None:
    files = programs(built_programs)
    output.mkdir(parents=True)
    sums = checksums((ROOT / "Cargo.lock").read_text())
    base = base_image((ROOT / "Dockerfile").read_text())
    files["compose.yaml"] = compose((ROOT / "compose.yaml").read_text(), image).encode()
    files["image.txt"] = f"{image}\n".encode()
    for name, target in TARGETS.items():
        files[f"sbom-{name}.cdx.json"] = (json.dumps(sbom(target, sums, base), indent=1) + "\n").encode()
    for name, content in files.items():
        (output / name).write_bytes(content)
    lines = (f"{hashlib.sha256(files[name]).hexdigest()}  {name}\n" for name in sorted(files))
    (output / "SHA256SUMS").write_text("".join(lines))


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--digest", help="of the image, such as sha256:0123")
    parser.add_argument("--programs", type=Path, help="the folder with anvaydb-linux-amd64 and -arm64")
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    if problem := problem_in_tag(args.tag, workspace_version()):
        print(f"[ERROR] {problem}", file=sys.stderr)
        return 1
    if args.output is None:
        return 0
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", args.digest or ""):
        parser.error("--output needs the --digest of the image")
    if args.programs is None:
        parser.error("--output needs the --programs")
    write(args.output, f"{IMAGE}@{args.digest}", args.programs)
    return 0


if __name__ == "__main__":
    sys.exit(main())

"""V01b-03 to V01b-05: what a release says about itself."""

import hashlib
import json
import re
import subprocess
import tempfile
import tomllib
import unittest
from pathlib import Path
from unittest import mock

import guide
from guide import files

ROOT = guide.ROOT
DIGEST = "sha256:" + "ab" * 32


class Release(unittest.TestCase):
    def test_the_list_of_parts_is_whole_and_consistent(self):
        lock = files.checksums((ROOT / "Cargo.lock").read_text())
        base = files.base_image((ROOT / "Dockerfile").read_text())
        for target in files.TARGETS.values():
            listed = files.sbom(target, lock, base)
            parts = [listed["metadata"]["component"], *listed["components"]]
            names = {part["name"] for part in parts}
            self.assertLessEqual({files.SERVER, "anvay-storage", "librocksdb-sys", "tokio", "tantivy"}, names)
            # Only tests, builds and benchmarks use these.
            self.assertFalse(names & {"bindgen", "quinn", "serde_derive", "hnsw_rs", "recall-bench"})
            native = {part["name"] for part in parts if part.get("purl", "").startswith("pkg:generic/")}
            self.assertEqual(native, {"aws-lc", "lz4", "rocksdb", "zstd"})
            self.assertEqual([part["bom-ref"] for part in parts if part["type"] == "container"], [base])
            for part in parts:
                if checksum := lock.get((part["name"], part["version"])):
                    self.assertEqual(part["hashes"], [{"alg": "SHA-256", "content": checksum}])
            refs = {part["bom-ref"] for part in parts}
            self.assertEqual(len(refs), len(parts))
            for dependency in listed["dependencies"]:
                self.assertLessEqual({dependency["ref"], *dependency["dependsOn"]}, refs)

    def test_a_library_that_is_not_known_is_an_error(self):
        package = {"name": "libz-sys", "version": "1.1.33", "links": "z", "manifest_path": "x"}
        for changed in (package, package | {"name": "lz4-sys", "version": "1.11.1", "links": "lz4"}):
            self.assertRaises(SystemExit, files.bundled, changed)
        self.assertIsNone(files.bundled(package | {"links": None}))

    def test_v01b_03_a_release_has_the_version_of_its_tag(self):
        version = files.workspace_version()
        self.assertIsNone(files.problem_in_tag(f"v{version}", version))
        for tag in (version, f"v{version}.1", "v9.9.9", "v", ""):
            self.assertTrue(files.problem_in_tag(tag, version), tag)
        text = guide.GUIDE.read_text()
        self.assertTrue(guide.names_this_version(text))
        self.assertFalse(guide.names_this_version(text.replace(version, "9.9.9", 1)))
        notes = (ROOT / "docs/release-notes.md").read_text()
        self.assertEqual((notes.count(f"/v{version}"), notes.count("/v")), (3, 3))
        steps = (ROOT / "docs/releasing.md").read_text()
        self.assertEqual(re.findall(r"(?: v|\"AnvayDB )(\d[\w.-]*)", steps), [version] * 3)
        sdk = tomllib.loads((ROOT / "sdk/python/pyproject.toml").read_text())["project"]["version"]
        self.assertEqual(sdk, version.replace("-alpha.", "a").replace("-beta.", "b").replace("-rc.", "rc"))

    def test_v01b_04_the_files_are_always_the_same_and_have_their_checksums(self):
        with tempfile.TemporaryDirectory() as folder:
            made, programs = [], Path(folder) / "programs"
            programs.mkdir()
            for name, machine in (("amd64", 62), ("arm64", 183)):
                (programs / f"anvaydb-linux-{name}").write_bytes(b"\x7fELF\x02\x01" + bytes(12) + bytes([machine, 0]))
            for name in ("one", "two"):
                output = Path(folder) / name
                files.write(output, f"{files.IMAGE}@{DIGEST}", programs)
                made.append({path.name: path.read_bytes() for path in output.iterdir()})
            self.assertEqual(*made)
            sums = dict(line.split("  ")[::-1] for line in made[0].pop("SHA256SUMS").decode().splitlines())
            self.assertEqual(sums, {name: hashlib.sha256(content).hexdigest() for name, content in made[0].items()})
            self.assertEqual(sorted(sums), [
                "anvaydb-linux-amd64", "anvaydb-linux-arm64", "compose.yaml", "image.txt",
                "sbom-amd64.cdx.json", "sbom-arm64.cdx.json",
            ])
            self.assertIn(f"image: {files.IMAGE}@{DIGEST}\n", made[0]["compose.yaml"].decode())
            self.assertNotIn(b"build", made[0]["compose.yaml"])
            json.loads(made[0]["sbom-arm64.cdx.json"])
            # One for the other processor, and one that is missing.
            (programs / "anvaydb-linux-amd64").write_bytes((programs / "anvaydb-linux-arm64").read_bytes())
            self.assertRaises(SystemExit, files.write, Path(folder) / "three", files.IMAGE, programs)
            (programs / "anvaydb-linux-amd64").unlink()
            self.assertRaises(FileNotFoundError, files.write, Path(folder) / "three", files.IMAGE, programs)
            self.assertFalse((Path(folder) / "three").exists())

    def test_v01b_05_the_guide_checks_the_signature_of_this_workflow(self):
        steps = guide.commands(guide.GUIDE.read_text())
        self.assertEqual(len(steps), 7)
        workflow = (ROOT / ".github/workflows/release.yml").read_text()
        self.assertIn("/.github/workflows/release.yml@refs/tags/v", steps[guide.SIGNATURE])
        self.assertIn(f"docker pull {guide.tag()}\n", steps[guide.DOWNLOAD])
        # What was checked is what is started.
        for step in (steps[guide.SIGNATURE], steps["3. Start it"]):
            self.assertIn('"$image"', step)
            self.assertNotIn(files.IMAGE, step)
        self.assertIn("guide.py --published", workflow)
        self.assertIn(f"IMAGE: {files.IMAGE}\n", workflow)

    def test_following_the_guide_removes_only_what_it_made(self):
        class Lab:
            """Stands in for Docker. The one step prints an id and fails."""

            docker = ["docker"]

            def __init__(self, listed: str, holder: str):
                self.listed, self.holder, self.removed = listed, holder, []

            def run(self, *args, check=True):
                if "rm" in args:
                    self.removed.append(args)
                output = self.holder if "--no-trunc" in args else self.listed if args[0] in ("ps", "volume") else ""
                return subprocess.CompletedProcess(args, 0, output)

        made, other = "ab" * 32, "cd" * 32
        volume = ("volume", "rm", guide.NAME)
        for listed, printed, holder, error, removed in (
            (f"other\n{guide.NAME}\n", made, "", "already", []),
            (f"{guide.NAME}-2\n", made, other, "exit 3", []),
            ("", "nothing", "", "exit 3", []),
            ("", made, made, "exit 3", [("rm", "-f", made), volume]),
            # Nothing tells whose the volume is once the container is gone.
            ("", made, "", "exit 3", []),
        ):
            lab = Lab(listed, holder)
            with self.assertRaisesRegex(AssertionError, error):
                guide.follow(lab, [f"echo {printed}", "exit 3"])
            self.assertEqual(lab.removed, removed)
        lab = Lab("", made)
        with mock.patch.object(guide, "SECONDS", 0.5), self.assertRaises(subprocess.TimeoutExpired):
            guide.follow(lab, [f"echo {made}", "exec sleep 5"])
        self.assertEqual(len(lab.removed), 2)


# Also run with the container, whose results are kept as evidence.
CASES = tuple(
    (name.removeprefix("test_"), lambda _, name=name: Release(name).debug())
    for name in unittest.TestLoader().getTestCaseNames(Release) if name.startswith("test_v01b")
)


if __name__ == "__main__":
    unittest.main()

"""V01b-01: runs the commands of docs/install.md as they are written."""

import json
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
GUIDE = ROOT / "docs/install.md"
SIGNATURE = "1. Check the signature"
TEXT = "Rejected atlas.example: directory listing."
# So long that only a guide that hangs reaches it.
SECONDS = 180

sys.path.insert(0, str(ROOT / "scripts/release"))
import files  # noqa: E402


def commands(guide: str) -> dict[str, str]:
    """The commands of each numbered step. Every one has some."""
    steps = {}
    for section in re.split(r"^## ", guide, flags=re.MULTILINE)[1:]:
        title, _, rest = section.partition("\n")
        blocks = re.findall(r"^```bash\n(.*?)^```$", rest, re.MULTILINE | re.DOTALL)
        if bool(blocks) != bool(re.match(r"\d+\. ", title)):
            raise AssertionError(f"commands and numbered steps do not match at {title!r}")
        if blocks:
            steps[title] = "".join(blocks)
    return steps


def tag() -> str:
    return f"{files.IMAGE}:{files.workspace_version()}"


def names_this_version(guide: str) -> bool:
    """Whether every version of AnvayDB in the guide is the one in Cargo.toml."""
    named = re.findall(r"(?:nyastech/anvaydb:|refs/tags/v|^# Install AnvayDB )(\S+)", guide, re.MULTILINE)
    return len(named) >= 4 and set(named) == {files.workspace_version()}


def run(docker: list[str], steps: dict[str, str]) -> str:
    """Runs the steps in one shell, which ends at the first that fails."""
    with tempfile.TemporaryDirectory() as folder:
        home = Path(folder)
        # The guide says `docker`, whether or not that needs sudo here.
        shim = home / "bin/docker"
        shim.parent.mkdir()
        shim.write_text(f'#!/bin/sh\nexec {" ".join(docker)} "$@"\n')
        shim.chmod(0o755)
        path = f"{shim.parent}:{os.environ['PATH']}" if docker != ["docker"] else os.environ["PATH"]
        env = {"PATH": path, "HOME": folder}
        script = "set -euo pipefail\n" + "\n".join(steps.values())
        done = subprocess.run(
            ["bash", "-c", script], cwd=home, env=env, capture_output=True, text=True, timeout=SECONDS,
        )
        left = sorted(path.name for path in home.iterdir())
        if done.returncode != 0 or left != ["bin"]:
            raise AssertionError(f"exit {done.returncode}, left {left}: {done.stdout[-1500:]} {done.stderr[-1500:]}")
        return done.stdout


def check_output(output: str) -> None:
    """One reply to the capture, and the same event before and after the restart."""
    replies = [json.loads(line) for line in output.splitlines() if line.startswith("{")]
    captured, *found = replies
    events = [[(event["id"], event["text"]) for event in reply["layers"]["events"]] for reply in found]
    if events != [[(captured["event_id"], TEXT)]] * 2:
        raise AssertionError(f"the guide printed something else: {output[-2000:]}")


def install_guide(lab) -> None:
    for kind, name in (("container", "anvaydb"), ("volume", "anvaydb-demo")):
        if lab.run(kind, "inspect", name, check=False).returncode == 0:
            raise AssertionError(f"there is a {kind} named {name} already, which this must not touch")
    steps = commands(GUIDE.read_text())
    del steps[SIGNATURE]  # Only a published image has one. The release checks it.
    if lab.run("image", "inspect", tag(), check=False).returncode == 0:
        raise AssertionError(f"there is an image {tag()} already, which this must not replace")
    lab.run("tag", lab.image, tag())
    try:
        check_output(run(lab.docker, steps))
    finally:
        # Left only if a step failed. Another's container may have taken the name meanwhile.
        if lab.run("inspect", "-f", "{{.Config.Image}}", "anvaydb", check=False).stdout.strip() == tag():
            lab.run("rm", "-f", "anvaydb")
            lab.run("volume", "rm", "-f", "anvaydb-demo")
        lab.run("image", "rm", tag(), check=False)


def parts(lab) -> None:
    """The server names the source files of the packages in it. Each has to be listed."""
    container = lab.run("create", lab.image).stdout.strip()
    lab.containers.append(container)
    with tempfile.TemporaryDirectory() as folder:
        path = Path(folder) / "anvaydb"
        archive = subprocess.run(
            [*lab.docker, "cp", f"{container}:/usr/local/bin/anvaydb", "-"], capture_output=True, check=True,
        )
        subprocess.run(["tar", "-x", "-C", folder], input=archive.stdout, check=True)
        found = re.findall(rb"/registry/src/[^/]+/([A-Za-z0-9_-]+?)-(\d+\.\d+\.\d+[^/\0]*)/", path.read_bytes())
    found = {(name.decode(), version.decode()) for name, version in found}
    architecture = lab.run("image", "inspect", "-f", "{{.Architecture}}", lab.image).stdout.strip()
    listed = files.built(files.TARGETS[architecture])
    if len(found) < 50 or not found <= listed:
        raise AssertionError(f"{len(found)} packages in the server, and not listed: {sorted(found - listed)}")


CASES = (
    ("v01b_01_the_install_guide_works_as_written", install_guide),
    ("v01b_02_every_package_in_the_server_is_listed", parts),
)


if __name__ == "__main__":
    # For the release: every step, with the published image and without any login.
    if sys.argv[1:] != ["--published"]:
        sys.exit("usage: guide.py --published")
    check_output(run(["docker"], commands(GUIDE.read_text())))
    print("[OK] the guide works")

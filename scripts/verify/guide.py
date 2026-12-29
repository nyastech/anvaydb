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
DOWNLOAD, SIGNATURE = "1. Get the image", "2. Check the signature"
# What the guide calls its container and its volume.
NAME = "anvaydb-guide"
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
    named = re.findall(r"(?:nyastech/anvaydb:|refs/tags/v|^# Install AnvayDB )([\w.-]+)", guide, re.MULTILINE)
    return len(named) >= 4 and set(named) == {files.workspace_version()}


class Failed(AssertionError):
    """With all that was printed before, such as the id of the container."""

    def __init__(self, reason: str, output: str):
        super().__init__(reason)
        self.output = output


def run(docker: list[str], steps: list[str]) -> str:
    """Runs the steps in one shell, which ends at the first that fails."""
    with tempfile.TemporaryDirectory() as folder:
        home = Path(folder)
        # The guide says `docker`, whether or not that needs sudo here.
        shim = home / "bin/docker"
        shim.parent.mkdir()
        shim.write_text(f'#!/bin/sh\nexec {" ".join(docker).replace("sudo ", "sudo --preserve-env=ANVAY_DEMO_TOKEN ")} "$@"\n')
        shim.chmod(0o755)
        path = f"{shim.parent}:{os.environ['PATH']}" if docker != ["docker"] else os.environ["PATH"]
        env = {"PATH": path, "HOME": folder}
        # The same Docker as for the checks before. The settings in the home folder can choose one.
        env |= {name: value for name, value in os.environ.items() if name.startswith("DOCKER_")}
        env.setdefault("DOCKER_CONFIG", str(Path.home() / ".docker"))
        script = "set -euo pipefail\n" + "\n".join(steps)
        done = subprocess.run(
            ["bash", "-c", script], cwd=home, env=env, capture_output=True, text=True, timeout=SECONDS,
        )
        left = sorted(path.name for path in home.iterdir())
        if done.returncode != 0 or left != ["bin"]:
            reason = f"exit {done.returncode}, left {left}: {done.stdout[-1500:]} {done.stderr[-1500:]}"
            raise Failed(reason, done.stdout)
        return done.stdout


def check_output(output: str) -> None:
    """One reply to the capture, and the same event before and after the restart."""
    replies = [json.loads(line) for line in output.splitlines() if line.startswith("{")]
    captured, *found = replies
    events = [[(event["id"], event["text"]) for event in reply["layers"]["events"]] for reply in found]
    if events != [[(captured["event_id"], TEXT)]] * 2:
        raise AssertionError(f"the guide printed something else: {output[-2000:]}")


class Docker:
    """The part of the container script's `Lab` that following the guide needs."""

    docker = ["docker"]

    def run(self, *args: str, check: bool = True) -> subprocess.CompletedProcess:
        return subprocess.run([*self.docker, *args], capture_output=True, text=True, check=check)


def follow(lab, steps: list[str]) -> None:
    """Runs the steps, and removes what they made if one fails. Touches nothing that was there before."""
    for kind in ("container", "volume"):
        # A list, since an error of Docker must not look like a free name.
        listed = {"container": ("ps", "-a", "--format", "{{.Names}}"), "volume": ("volume", "ls", "-q")}[kind]
        if NAME in lab.run(*listed).stdout.split():
            raise AssertionError(f"there is a {kind} named {NAME} already, which this must not touch")
    try:
        output = run(lab.docker, steps)
    except (Failed, subprocess.TimeoutExpired) as error:
        # Another's container may have taken the name meanwhile. This one's id was printed. If it is gone, its
        # volume can still be there.
        # What a guide that took too long had printed comes as bytes.
        printed = error.output.decode(errors="replace") if isinstance(error.output, bytes) else error.output or ""
        container = lab.run("ps", "-a", "--no-trunc", "-q", "-f", f"name=^/{NAME}$").stdout.strip()
        if re.search(r"^[0-9a-f]{64}$", printed, re.MULTILINE):
            if container and container in printed:
                # By its id, since the name could be another's by now.
                lab.run("rm", "-f", container, check=False)
            # Docker keeps a volume that a container uses.
            lab.run("volume", "rm", NAME, check=False)
        raise
    check_output(output)


def install_guide(lab) -> None:
    steps = commands(GUIDE.read_text())
    # Only a published image can be downloaded and has a signature. The release does that part.
    del steps[SIGNATURE]
    steps[DOWNLOAD] = f"image={lab.image}\n"
    follow(lab, list(steps.values()))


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
    follow(Docker(), list(commands(GUIDE.read_text()).values()))
    print("[OK] the guide works")

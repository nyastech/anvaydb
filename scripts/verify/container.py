#!/usr/bin/env python3
"""V09a-13 and V09a-14: builds the image and runs the documented container
example on it. Also measures clean starts, and runs V01b of `guide.py`,
V11 of `disks.py` and V12a of `transfers.py`. Writes JUnit and metrics for the evidence record. Every container, volume and image it makes is removed again."""

import argparse
import json
import os
import secrets
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import traceback
import urllib.error
import urllib.request
from pathlib import Path
from xml.sax.saxutils import quoteattr

import disks
import guide
import test_release
import transfers

CHECKOUT = Path(__file__).resolve().parents[2]
SCOPE = "org:demo/dept:sales/agent:prospector"
READY_SECONDS = 30
INDEXED_SECONDS = 15
IDLE_SECONDS = 5
SERVE = ("serve", "--data-dir", "/data", "--profile", "demo")


def docker_command() -> list[str]:
    for command in (["docker"], ["sudo", "-n", "docker"]):
        if shutil.which(command[0]) and subprocess.run([*command, "info"], capture_output=True).returncode == 0:
            return command
    raise SystemExit("[ERROR] Docker is not available")


class Lab:
    """Makes containers and volumes under one name of its own."""

    def __init__(self) -> None:
        self.docker = docker_command()
        self.name = f"anvay-verify-{secrets.token_hex(6)}"
        self.image = f"{self.name}:local"
        self.token = secrets.token_hex(32)
        self.made = 0
        self.volumes: list[str] = []
        self.containers: list[str] = []

    def run(self, *args: str, check: bool = True) -> subprocess.CompletedProcess:
        # Compose prefers what the shell has. That could be the settings of a real installation.
        kept = {name: value for name, value in os.environ.items() if not name.startswith(("ANVAY_", "COMPOSE_"))}
        result = subprocess.run([*self.docker, *args], capture_output=True, text=True, cwd=CHECKOUT, env=kept)
        if check and result.returncode != 0:
            raise RuntimeError(f"docker {args[0]} failed: {result.stderr[-2000:]}")
        return result

    def build(self) -> None:
        self.run("build", "-t", self.image, ".")

    def volume(self, *options: str) -> str:
        self.made += 1
        name = f"{self.name}-{self.made}"
        self.run("volume", "create", *options, name)
        self.volumes.append(name)
        return name

    def start(
        self, volume: str, *, token: bool = True, options: tuple[str, ...] = (), command: tuple[str, ...] = SERVE
    ) -> str:
        """Starts the documented command, or another, and returns the container's name."""
        self.made += 1
        name = f"{self.name}-{self.made}"
        self.containers.append(name)
        # sudo drops the environment, so the token goes through a private file.
        with tempfile.NamedTemporaryFile("w", suffix=".env") as env:
            if token:
                env.write(f"ANVAY_DEMO_TOKEN={self.token}\n")
                env.flush()
            self.run(
                "run", "-d", "--name", name, "-p", "127.0.0.1::3141", "-v", f"{volume}:/data",
                "--env-file", env.name, *options, self.image, *command,
            )
        return name

    def remove(self, name: str) -> None:
        self.run("rm", "-f", name)
        self.containers.remove(name)

    def processes(self, name: str, column: str) -> list[str]:
        """One figure for every process in the container."""
        # Docker needs the process id to tell which ones are the container's.
        lines = self.run("top", name, "-eo", f"pid,{column}").stdout.splitlines()[1:]
        return [line.split()[1] for line in lines]

    def address(self, name: str) -> str:
        return "http://" + self.run("port", name, "3141/tcp").stdout.split()[0]

    def wait_ready(self, name: str) -> str:
        deadline = time.monotonic() + READY_SECONDS
        while time.monotonic() < deadline:
            try:
                base = self.address(name)
                with urllib.request.urlopen(f"{base}/v1/admin/ready", timeout=2) as answer:
                    if answer.status == 200:
                        return base
            except (OSError, RuntimeError, IndexError):
                pass
            time.sleep(0.02)
        raise AssertionError(f"not ready: {self.run('logs', name, check=False).stderr[-2000:]}")

    def request(self, base: str, path: str, body: dict | None = None) -> tuple[int, dict]:
        data = None if body is None else json.dumps(body).encode()
        headers = {
            "Authorization": f"Bearer {self.token}",
            "X-Cortex-Actor": "agent:prospector",
            "Content-Type": "application/json",
        }
        request = urllib.request.Request(base + path, data, headers)
        try:
            with urllib.request.urlopen(request, timeout=10) as answer:
                return answer.status, json.load(answer)
        except urllib.error.HTTPError as error:
            return error.code, json.load(error)

    def clear(self) -> None:
        for name in self.containers:
            # Also the volume of one that was started without a name for it.
            self.run("rm", "-f", "-v", name, check=False)
        for name in self.volumes:
            self.run("volume", "rm", "-f", name, check=False)
        self.containers, self.volumes = [], []

    def clean(self) -> None:
        self.clear()
        self.run("image", "rm", "-f", self.image, check=False)


def capture_body(text: str) -> dict:
    return {
        "scope": SCOPE,
        "modality": "feedback",
        "content": {"kind": "text", "text": text},
        "context": {"observed_at": "2026-12-23T06:00:00Z", "labels": ["review"]},
        "idempotency_key": "demo-review-001",
    }


def recall_body(scope: str) -> dict:
    limits = {"events": 3, "facts": 2}
    include = ["events", "facts"]
    return {"scope": scope, "query": "directory listing", "include": include, "budgets": {"per_layer_limits": limits}}


def expect(actual: object, expected: object) -> None:
    if actual != expected:
        raise AssertionError(f"expected {expected!r}, got {actual!r}")


def documented_example(lab: Lab) -> None:
    text = "Rejected atlas.example because it is a directory listing."
    capture = "/v1/experience?wait=captured"
    volume = lab.volume()
    container = lab.start(volume)
    base = lab.wait_ready(container)
    status, captured = lab.request(base, capture, capture_body(text))
    expect(status, 202)
    event_id = captured["event_id"]
    deadline = time.monotonic() + INDEXED_SECONDS
    while lab.request(base, f"/v1/events/{event_id}/status")[1].get("status") != "indexed":
        if time.monotonic() > deadline:
            raise AssertionError("not indexed in time")
        time.sleep(0.1)

    def check_recall() -> None:
        status, found = lab.request(base, "/v1/recall", recall_body(SCOPE))
        expect(status, 200)
        expect(sorted(found["layers"]), ["events", "facts"])
        expect(found["layers"]["facts"], [])
        events = [(e["id"], e["text"], e["context"]["observed_at"]) for e in found["layers"]["events"]]
        expect(events, [(event_id, text, "2026-12-23T06:00:00Z")])

    check_recall()
    lab.run("restart", container)
    base = lab.wait_ready(container)
    check_recall()
    # A new container with the old volume is the same as a restart.
    lab.remove(container)
    container = lab.start(volume)
    base = lab.wait_ready(container)
    status, again = lab.request(base, capture, capture_body(text))
    expect((status, again["event_id"], again["replayed"]), (202, event_id, True))
    status, conflict = lab.request(base, capture, capture_body("Something else."))
    expect((status, conflict["error_code"]), (409, "PAYLOAD_MISMATCH"))
    for scope in ("org:demo/dept:hr", "org:other"):
        status, denied = lab.request(base, "/v1/recall", recall_body(scope))
        expect(status, 403)
        expect(denied, {"error_code": "FORBIDDEN", "message": "access denied", "details": {}})
    lab.remove(container)


def safe_defaults(lab: Lab) -> None:
    volume = lab.volume()
    container = lab.start(volume)
    lab.wait_ready(container)
    image = json.loads(lab.run("image", "inspect", lab.image).stdout)[0]
    user = image["Config"]["User"]
    if user in ("", "0", "root") or user.startswith(("0:", "root:")):
        raise AssertionError(f"the image runs as {user!r}")
    expect(lab.processes(container, "uid"), ["65532"])
    health = ""
    deadline = time.monotonic() + READY_SECONDS
    while health != "healthy":
        if time.monotonic() > deadline:
            raise AssertionError(f"health is {health!r}")
        time.sleep(0.2)
        health = lab.run("inspect", "-f", "{{.State.Health.Status}}", container).stdout.strip()
    lab.run("stop", container)
    expect(lab.run("inspect", "-f", "{{.State.ExitCode}}", container).stdout.strip(), "0")

    def content() -> bytes:
        archive = subprocess.run([*lab.docker, "cp", f"{container}:/data", "-"], capture_output=True, check=True)
        return archive.stdout

    before = content()
    refused = lab.start(volume, token=False)
    expect(lab.run("wait", refused).stdout.strip(), "1")
    if "ANVAY_DEMO_TOKEN" not in lab.run("logs", refused).stderr:
        raise AssertionError("the refusal does not say what is missing")
    expect(content() == before, True)
    # The restrictions that compose.yaml sets leave the server working.
    hardened = ("--read-only", "--cap-drop=ALL", "--security-opt=no-new-privileges")
    lab.wait_ready(lab.start(volume, options=hardened))


def clean_start(lab: Lab) -> dict:
    volume = lab.volume()
    began = time.monotonic()
    container = lab.start(volume)
    lab.wait_ready(container)
    ready_ms = (time.monotonic() - began) * 1000
    time.sleep(IDLE_SECONDS)
    memory = lab.processes(container, "rss")
    lab.remove(container)
    return {"ready_ms": ready_ms, "idle_rss_mib": sum(map(int, memory)) / 1024}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--starts", type=int, default=5)
    parser.add_argument("--image", help="test this one, which is there already, and keep it")
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=True)
    # So that a run that is stopped also removes what it made.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    lab = Lab()
    if args.image:
        lab.image = args.image
    failures, cases, starts = 0, [], []
    try:
        if not args.image:
            lab.build()
        size = int(lab.run("image", "inspect", "-f", "{{.Size}}", lab.image).stdout)
        for name, case in (
            ("v09a_13_the_documented_container_example_works", documented_example),
            ("v09a_14_the_container_is_safe_by_default", safe_defaults),
            *guide.CASES,
            *test_release.CASES,
            *disks.CASES,
            *transfers.CASES,
        ):
            began, failure = time.monotonic(), ""
            try:
                case(lab)
            except Exception:  # Any problem is a failed case, and the rest still runs.
                failures += 1
                failure = f"<failure message={quoteattr(traceback.format_exc())}/>"
                traceback.print_exc()
            finally:
                # What is left would slow the next case and the clean starts down.
                lab.clear()
            seconds = time.monotonic() - began
            cases.append(f'<testcase classname="container" name="{name}" time="{seconds:.3f}">{failure}</testcase>')
        starts = [clean_start(lab) for _ in range(args.starts)]
    finally:
        lab.clear() if args.image else lab.clean()
    suite = f'<testsuite name="container" tests="{len(cases)}" failures="{failures}">{"".join(cases)}</testsuite>'
    (args.output / "tests.xml").write_text(f"<testsuites>{suite}</testsuites>\n")
    metrics = {
        "container_starts": len(starts),
        "container_ready_ms": max(start["ready_ms"] for start in starts),
        "container_idle_rss_mib": max(start["idle_rss_mib"] for start in starts),
        "image_bytes": size,
    }
    report = {"metrics": metrics, "container_starts": starts}
    (args.output / "container.json").write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps(metrics, indent=2))
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())

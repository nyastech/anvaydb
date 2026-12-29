#!/usr/bin/env python3
"""V12b: runs `deploy/single-host` through its life in local Docker, while a client goes on storing events.

Each cycle restarts the server, moves it to another disk with more memory, replaces its token, goes back to the
published release and forward again, starts a second server on the same disk, and moves all to a server elsewhere.
Everything it makes is removed again. All data is made up."""

import argparse
import json
import os
import shutil
import signal
import socket
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path

from container import CHECKOUT, Lab
from disks import HELPER

RELEASE = "ghcr.io/nyastech/anvaydb@sha256:3f8d6ca4a0368590d5ebf61294498016af7dc4ca3562ac120d09362d8a8a9a28"
COMPOSE = CHECKOUT / "deploy/single-host/compose.yaml"
ACTOR = "agent:prospector"
SCOPE = "org:acme/dept:sales/agent:prospector"
STORE = ("--data-dir", "/data/store")
PATIENCE_SECONDS = 60
PLACES = ("checkpoints", "ledger", "mark")


def require(holds: bool, what: str) -> None:
    if not holds:
        raise AssertionError(what)


def free_address() -> str:
    with socket.socket() as found:
        found.bind(("127.0.0.1", 0))
        return f"127.0.0.1:{found.getsockname()[1]}"


class Host:
    """One machine with the example on it."""

    def __init__(self, lab: Lab, root: Path, name: str) -> None:
        self.lab, self.root, self.project = lab, root / name, f"{lab.name}-{name}"
        self.image, self.memory, self.address = lab.image, "1g", free_address()
        self.root.mkdir()
        self.data = self.disk("data-0")
        for place in PLACES:
            self.disk(place)
        urls = zip(("BACKUP", "LEDGER", "MARK"), PLACES, strict=True)
        (self.root / "settings.env").write_text("".join(f"ANVAY_{name}_URL=file:///{place}\n" for name, place in urls))
        mounts = {"volumes": [f"{self.root / place}:/{place}" for place in PLACES] + [f"{self.root}:/host"]}
        (self.root / "places.json").write_text(json.dumps({"services": {"anvaydb": mounts}}))
        self.token = ""

    def disk(self, name: str) -> Path:
        folder = self.root / name
        folder.mkdir()
        self.shell(f"chown 65532:65532 /host/{name} && chmod 700 /host/{name}")
        return folder

    def shell(self, script: str) -> str:
        """As root, since the files are the server's."""
        return self.lab.run("run", "--rm", "--network", "none", "-v", f"{self.root}:/host", HELPER, "sh", "-ec", script).stdout

    def compose(self, *words: str, check: bool = True, project: str = ""):
        settings = {
            "ANVAY_IMAGE": self.image, "ANVAY_DATA": self.data, "ANVAY_ADDRESS": self.address,
            "ANVAY_MEMORY": self.memory, "ANVAY_SETTINGS": self.root / "settings.env",
        }
        # sudo drops the environment, so the values go through a file.
        values = self.root / "compose.env"
        values.write_text("".join(f"{name}={value}\n" for name, value in settings.items()))
        files = ("-f", str(COMPOSE), "-f", str(self.root / "places.json"))
        return self.lab.run("compose", "-p", project or self.project, "--env-file", str(values), *files, *words, check=check)

    def once(self, *words: str) -> str:
        return self.compose("run", "--rm", "-T", "--no-deps", "anvaydb", *words).stdout

    def access(self, *words: str) -> dict:
        return json.loads(self.compose("exec", "-T", "anvaydb", "anvaydb", "access", *STORE, *words).stdout)

    def up(self) -> None:
        self.compose("up", "-d")
        deadline = time.monotonic() + PATIENCE_SECONDS
        while self.ask("/v1/admin/ready")[0] != 200:
            require(time.monotonic() < deadline, f"not ready: {self.compose('logs', check=False).stdout[-2000:]}")
            time.sleep(0.02)

    def down(self) -> None:
        self.compose("stop")
        name = self.compose("ps", "-aq").stdout.strip()
        code = self.lab.run("inspect", "-f", "{{.State.ExitCode}}", name).stdout.strip()
        require(code == "0", f"the server stopped with {code}")
        self.compose("rm", "-f")

    def ask(self, path: str, body: dict | None = None, token: str | None = None) -> tuple[int, dict]:
        """The status is 0 if no server answered."""
        data = None if body is None else json.dumps(body).encode()
        headers = {"Authorization": f"Bearer {token or self.token}", "Content-Type": "application/json"}
        request = urllib.request.Request(f"http://{self.address}{path}", data, headers)
        try:
            with urllib.request.urlopen(request, timeout=10) as answer:
                return answer.status, json.load(answer)
        except urllib.error.HTTPError as error:
            return error.code, json.loads(error.read() or b"{}")
        except (OSError, ValueError):
            return 0, {}

    def issue(self) -> str:
        """Replaces the token. Returns the name of the new one."""
        made = self.access("issue", "--actor", ACTOR)
        self.token = made["token"]
        return made["credential"]


class Client(threading.Thread):
    """Stores one event after another. One without an answer is sent again with the same key."""

    def __init__(self, host: Host) -> None:
        super().__init__(daemon=True)
        self.host, self.stored, self.ended, self.wrong = host, {}, threading.Event(), []

    def run(self) -> None:
        number = 0
        while not self.ended.is_set():
            text = f"Review {number}: rejected atlas-{number}.example, a directory listing."
            body = {
                "scope": SCOPE, "modality": "feedback", "content": {"kind": "text", "text": text},
                "context": {"observed_at": "2026-12-23T06:00:00Z", "labels": ["review"]}, "idempotency_key": f"review-{number}",
            }
            status, reply = self.host.ask("/v1/experience?wait=captured", body)
            if status == 202:
                self.stored[reply["event_id"]] = text
                number += 1
            elif status not in (0, 503):
                self.wrong.append((status, reply))
                return
            time.sleep(0.02)

    def goes_on(self) -> None:
        """Until something new was stored after this."""
        before, deadline = len(self.stored), time.monotonic() + PATIENCE_SECONDS
        while len(self.stored) < before + 5:
            require(not self.wrong, f"refused: {self.wrong}")
            require(time.monotonic() < deadline, "nothing is stored any more")
            time.sleep(0.02)


def answers(host: Host, stored: dict[str, str]) -> tuple[dict, int]:
    """What a server tells about each event, and how many it does not have as they were stored."""
    told = {event: host.ask(f"/v1/events/{event}") for event in stored}
    return told, sum(status != 200 or stored[event] not in json.dumps(reply) for event, (status, reply) in told.items())


def record_facts(host: Host, source: str) -> None:
    """A fact and its correction. Remembers when only the first was known."""
    fact = {"scope": SCOPE, "subject": "atlas", "predicate": "budget", "valid": {"from": "2026-01-01T00:00:00Z"}}
    status, first = host.ask("/v1/facts", fact | {"value": 500, "verified": True, "sources": [source]})
    require(status == 201, f"no fact: {status} {first}")
    status, reply = host.ask("/v1/facts/correct", fact | {"value": 800, "based_on": first["revision"]})
    require(status == 201, f"no correction: {status} {reply}")
    host.known_at = first["recorded_at"]


def history(host: Host) -> list[dict]:
    """What the fact is now, and what it was known to be before its correction."""
    asked = {"scope": SCOPE, "subject": "atlas", "predicate": "budget", "valid_at": "2026-06-01T00:00:00Z"}
    told = [host.ask("/v1/facts/ask", asked | at) for at in ({}, {"known_at": host.known_at})]
    values = [[value["value"] for claim in reply.get("claims", []) for value in claim["versions"]] for _, reply in told]
    require(values == [[800], [500]], f"other facts: {told}")
    return [reply for _, reply in told]


def away(host: Host, change) -> float:
    """Milliseconds from the stop until the server is ready after the change."""
    began = time.monotonic()
    host.down()
    change()
    host.up()
    return (time.monotonic() - began) * 1000


def cycle(lab: Lab, root: Path, host: Host, client: Client, number: int) -> dict:
    row = {"cycle": number}
    row["restart_ms"] = away(host, lambda: None)
    client.goes_on()

    def resize() -> None:
        host.once("backup", *STORE)
        old, host.data = host.data, host.disk(f"data-{number + 1}")
        host.shell(f"cp -a /host/{old.name}/. /host/{host.data.name}/ && rm -r /host/{old.name}")
        host.memory = f"{1 + number % 2 * 2}g"

    row["resize_ms"] = away(host, resize)
    client.goes_on()

    old_token, old = host.token, host.credential
    host.credential = host.issue()
    client.goes_on()
    host.access("revoke", "--credential", old)
    row["old_token_refused"] = host.ask(f"/v1/events/{next(iter(client.stored))}", token=old_token)[0] == 401
    client.goes_on()

    def go_to(image: str) -> None:
        host.once("backup", *STORE)
        host.image = image

    row["rollback_ms"] = away(host, lambda: go_to(RELEASE))
    client.goes_on()
    row["upgrade_ms"] = away(host, lambda: go_to(lab.image))
    client.goes_on()

    address, host.address = host.address, free_address()
    second = f"{host.project}-second"
    host.compose("up", "-d", "--no-deps", project=second)
    name = host.compose("ps", "-aq", project=second).stdout.strip()
    deadline = time.monotonic() + PATIENCE_SECONDS
    said = ""
    while "owns the data directory" not in said and time.monotonic() < deadline:
        said = lab.run("logs", name).stderr
        time.sleep(0.1)
    row["second_refused"] = "owns the data directory" in said and host.ask("/v1/admin/ready")[0] == 0
    host.compose("down", project=second)
    host.address = address
    client.goes_on()

    host.down()
    stored = dict(client.stored)
    host.once("export", *STORE, "--to", f"/host/checkpoints/export-{number}")
    other = Host(lab, root, f"elsewhere-{number}")
    host.shell(f"mv /host/checkpoints/export-{number} /host/export-{number}")
    lab.run("run", "--rm", "--network", "none", "-v", f"{root}:/all", HELPER, "sh", "-ec",
            f"mv /all/{host.root.name}/export-{number} /all/{other.root.name}/export")
    other.once("import", "--from", "/host/export", *STORE)
    host.up()
    other.up()
    other.issue()
    other.known_at = host.known_at
    here, lost = answers(host, stored)
    there, _ = answers(other, stored)
    row |= {"stored": len(stored), "lost": lost, "different": sum(here[event] != there[event] for event in stored)}
    row["same_history"] = history(host) == history(other)
    row["disk_bytes"] = int(host.shell(f"du -sk /host/{host.data.name}").split()[0]) * 1024
    other.compose("down")
    return row


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--cycles", type=int, default=5)
    parser.add_argument("--image", help="test this one, which is there already, and keep it")
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=True)
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    lab, rows, hosts = Lab(), [], []
    root = Path(tempfile.mkdtemp(prefix="lifecycle-", dir=args.output)).resolve()
    try:
        if args.image:
            lab.image = args.image
        else:
            lab.build()
        lab.run("pull", "-q", RELEASE)
        host = Host(lab, root, "first")
        hosts.append(host)
        host.up()
        host.access("new-tenant")
        host.access("grant", "--actor", ACTOR, "--scope", SCOPE, "--action", "capture,lookup,recall,decide")
        host.credential = host.issue()
        print("ready", host.ask("/v1/admin/ready"))
        client = Client(host)
        client.start()
        client.goes_on()
        record_facts(host, next(iter(client.stored)))
        for number in range(args.cycles):
            rows.append(cycle(lab, root, host, client, number))
            print(json.dumps(rows[-1]), flush=True)
        client.ended.set()
        client.join()
    finally:
        names = lab.run("ps", "-aq", "--filter", f"name={lab.name}", check=False).stdout.split()
        if names:
            lab.run("rm", "-f", *names, check=False)
        lab.run("run", "--rm", "--network", "none", "-v", f"{root}:/all", HELPER, "sh", "-c", "rm -rf /all/*", check=False)
        shutil.rmtree(root, ignore_errors=True)
        for network in lab.run("network", "ls", "-q", "--filter", f"name={lab.name}", check=False).stdout.split():
            lab.run("network", "rm", network, check=False)
        lab.clear() if args.image else lab.clean()
    (args.output / "lifecycle.json").write_text(json.dumps({"cycles": rows}, indent=2) + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())

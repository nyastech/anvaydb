#!/usr/bin/env python3
"""V11-04: makes a data directory with the server of an earlier version, for the upgrade
tests. Give it that server and a name. All data is synthetic, and so is the token.

    old_stores.py target/release/anvaydb phase-6b crates/anvay-storage/tests/fixtures

RocksDB writes the name of the machine into its files. So this refuses to run unless that is
"synthetic", as in a container with `--hostname synthetic`.
"""

import argparse
import json
import socket
import subprocess
import tarfile
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

TOKEN = "synthetic-token-of-the-upgrade-tests"
ACTOR = "agent:prospector"
SCOPE = "org:demo/dept:sales/agent:prospector"


class Server:
    def __init__(self, binary: Path, data: Path) -> None:
        command = [binary, "serve", "--data-dir", data, "--profile", "demo", "--listen", "127.0.0.1:0"]
        env = {"ANVAY_DEMO_TOKEN": TOKEN}
        self.process = subprocess.Popen(command, env=env, stdout=subprocess.PIPE, text=True)
        self.base = self.process.stdout.readline().strip().removeprefix("listening on ")

    def ask(self, method: str, path: str, body: dict | None = None) -> tuple[int, dict]:
        headers = {"Authorization": f"Bearer {TOKEN}", "X-Cortex-Actor": ACTOR, "Content-Type": "application/json"}
        data = None if body is None else json.dumps(body).encode()
        request = urllib.request.Request(self.base + path, data, headers, method=method)
        try:
            with urllib.request.urlopen(request, timeout=30) as reply:
                return reply.status, json.loads(reply.read() or b"{}")
        except urllib.error.HTTPError as error:
            return error.code, {}

    def capture(self, key: str, content: dict) -> dict:
        body = {
            "scope": SCOPE,
            "modality": "feedback",
            "content": content,
            "context": {"observed_at": "2026-12-23T06:00:00Z", "labels": ["review"]},
            "idempotency_key": key,
        }
        status, reply = self.ask("POST", "/v1/experience?wait=captured", body)
        if status not in (200, 201, 202):
            raise SystemExit(f"[ERROR] capture was refused: {status}")
        return reply


def facts(server: Server, source: str) -> list[dict]:
    """Records facts, if this version has them."""
    known = []
    for number in range(5):
        fact = {
            "scope": SCOPE, "subject": f"campaign {number}", "predicate": "budget", "value": number,
            "verified": True, "valid": {"from": "2026-01-01T00:00:00Z"}, "sources": [source],
        }
        status, _ = server.ask("POST", "/v1/facts", fact)
        if status == 404:
            return []
        if status != 201:
            raise SystemExit(f"[ERROR] a fact was refused: {status}")
        known.append({"subject": fact["subject"], "value": number})
    return known


def erase(server: Server, event: str) -> bool:
    """Erases an event, if this version can, and waits until nothing has it any more."""
    status, reply = server.ask("POST", "/v1/events/erase", {"scope": SCOPE, "event_ids": [event]})
    if status in (404, 405):
        return False
    path = f"/v1/erasures/{reply['erasures'][0]}"
    end = time.monotonic() + 60
    while server.ask("GET", path)[1].get("status") != "complete":
        if time.monotonic() > end:
            raise SystemExit("[ERROR] an erasure did not end")
        time.sleep(0.1)
    return True


def fill(server: Server) -> dict:
    events = []
    for number in range(20):
        text = f"Review {number}: directory listings are no leads."
        stored = server.capture(f"key-{number}", {"kind": "text", "text": text})
        events.append({"id": stored["event_id"], "key": f"key-{number}", "text": text})
    known = facts(server, events[0]["id"])
    review = {"subject": "directories", "decision": "reject", "campaign": {}, "reviewer": "user:asha", "reason": "No leads."}
    stored = server.capture("review", {"kind": "json", "data": {"review": review}})
    counts = stored.get("review", {}).get("counts", False)
    erased = [event["id"] for event in events[-2:] if erase(server, event["id"])]
    return {"events": events, "facts": known, "erased": erased, "review": stored["event_id"], "review_counts": counts}


def pack(data: Path, to: Path) -> None:
    """Only what cannot be built again, and nothing of who made it."""
    def plain(entry: tarfile.TarInfo) -> tarfile.TarInfo | None:
        # The log of RocksDB tells about the machine, and no start needs it.
        if Path(entry.name).name in ("LOG", "LOCK") or Path(entry.name).name.startswith("LOG.old"):
            return None
        entry.uid = entry.gid = entry.mtime = 0
        entry.uname = entry.gname = ""
        return entry
    with tarfile.open(to, "w:gz") as archive:
        for name in ("FORMAT", "db"):
            archive.add(data / name, name, filter=plain)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("name")
    parser.add_argument("folder", type=Path)
    given = parser.parse_args()
    if socket.gethostname() != "synthetic":
        raise SystemExit("[ERROR] the machine must be called synthetic, see the top of this file")
    with tempfile.TemporaryDirectory() as folder:
        data = Path(folder) / "data"
        server = Server(given.binary.resolve(), data)
        try:
            expected = fill(server)
        finally:
            # As in a crash, so that the log is part of the upgrade.
            server.process.kill()
            server.process.wait()
        pack(data, given.folder / f"{given.name}.tar.gz")
    (given.folder / f"{given.name}.json").write_text(json.dumps(expected, indent=1) + "\n")


if __name__ == "__main__":
    main()

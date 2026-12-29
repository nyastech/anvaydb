#!/usr/bin/env python3
"""Kills a busy server again and again, and compares what it has with what it said.

Several clients store events, change facts and erase events. The server gets SIGKILL at a
random moment, also while it starts. After each kill:
- every event that was confirmed is there, with its text, unless its erasure was requested;
- every confirmed erasure still holds;
- each fact has the last confirmed value, or the one whose reply was lost;
- a request without a reply can be sent again, and then counts once.
At the end an export must list exactly these events. SIGKILL leaves the page cache, so this
says nothing about a power loss, which `torn_writes.rs` covers.

Runs every night on main (`.github/workflows/nightly.yml`), or by hand:
    cargo build --release --locked -p anvay-api
    python3 scripts/verify/crashes.py --server target/release/anvaydb --minutes 1"""

import argparse
import http.client
import json
import random
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

SCOPE = "org:demo/dept:sales/agent:prospector"
TOKEN = "synthetic-token-of-the-crash-tests"
CLIENTS = 6
# Of the events from before the last start, how many are looked up after a kill. The export checks all.
OLDER = 200
START_SECONDS = 60
# Then a new store is begun, or the checks would take longer than the work.
MOST_MINUTES = 3


class Lost(Exception):
    """No reply, so the request may or may not have counted."""


class Client:
    """One connection of one thread."""

    def __init__(self, address: str):
        self.connection = http.client.HTTPConnection(address, timeout=30)

    def ask(self, method: str, path: str, body: dict | None = None) -> tuple[int, dict]:
        headers = {"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"}
        try:
            self.connection.request(method, f"/v1/{path}", body and json.dumps(body), headers)
            reply = self.connection.getresponse()
            return reply.status, json.loads(reply.read())
        except (OSError, http.client.HTTPException, ValueError) as error:
            self.connection.close()
            raise Lost(repr(error)) from error

    def expect(self, status: int, method: str, path: str, body: dict | None = None) -> dict:
        found, reply = self.ask(method, path, body)
        if found != status:
            raise AssertionError(f"{method} {path} {body}: {found} {reply}, not {status}")
        return reply


class Writer:
    """What one client asked for, and what it was told."""

    def __init__(self, number: int, seed: int):
        self.number, self.random = number, random.Random(f"{seed}/{number}")
        self.made = 0
        self.stored: dict[str, str] = {}
        # With their first words, which nothing else has.
        self.erased: dict[str, str] = {}
        self.lost_at = 0.0
        # What had no reply when the server was killed.
        self.capturing: dict | None = None
        self.erasing: str | None = None
        self.changing = False
        self.revision = 0
        self.failure: BaseException | None = None

    def event(self) -> dict:
        self.made += 1
        # One word that no other event has, and a size that spreads over several blocks at times.
        text = f"word{self.number}x{self.made} " + "filler " * self.random.choices((1, 20, 3000), (10, 10, 1))[0]
        return {
            "scope": SCOPE, "modality": "feedback", "content": {"kind": "text", "text": text},
            "context": {"observed_at": "2026-12-23T06:00:00Z"}, "idempotency_key": f"{self.number}-{self.made}",
        }

    def capture(self, client: Client) -> None:
        self.capturing = self.capturing or self.event()
        reply = client.expect(202, "POST", "experience?wait=captured", self.capturing)
        event = reply["event_id"]
        if event in self.stored or event in self.erased:
            raise AssertionError(f"{self.capturing['idempotency_key']} got the ID of another event, {event}")
        self.stored[event] = self.capturing["content"]["text"]
        self.capturing = None

    def erase(self, client: Client) -> None:
        self.erasing = self.erasing or self.random.choice(list(self.stored))
        client.expect(202, "POST", "events/erase", {"scope": SCOPE, "event_ids": [self.erasing]})
        self.forget(self.erasing)

    def forget(self, event: str) -> None:
        self.erased[event] = self.stored.pop(event).split()[0]
        self.erasing = None

    def claim(self) -> dict:
        return {"scope": SCOPE, "subject": f"subject{self.number}", "predicate": "count"}

    def change(self, client: Client) -> None:
        """The value of the fact is always its revision."""
        self.changing = True
        body = self.claim() | {"value": self.revision + 1, "valid": {"from": "2026-01-01T00:00:00Z"}}
        if self.revision:
            client.expect(201, "POST", "facts/correct", body | {"based_on": self.revision})
        else:
            client.expect(201, "POST", "facts", body | {"verified": True})
        self.revision += 1
        self.changing = False

    def work(self, address: str) -> None:
        """Until the server is gone."""
        client = Client(address)
        try:
            while True:
                kind = self.random.random()
                if kind < 0.1 and self.stored:
                    self.erase(client)
                elif kind < 0.25:
                    self.change(client)
                else:
                    self.capture(client)
        except Lost:
            self.lost_at = time.monotonic()
        except BaseException as error:
            self.failure = error

    def check(self, address: str, older: int) -> None:
        """Requires all that was confirmed, then sends again what had no reply."""
        client = Client(address)
        ids = list(self.stored)
        recent, before = ids[-older:], ids[:-older]
        for event in recent + self.random.sample(before, min(older, len(before))):
            status, reply = client.ask("GET", f"events/{event}")
            if event == self.erasing and status == 404:
                continue
            if status != 200 or reply["content"].get("text") != self.stored[event]:
                raise AssertionError(f"event {event} was confirmed and is now {status} {str(reply)[:300]}")
        for event in self.random.sample(sorted(self.erased), min(older, len(self.erased))):
            client.expect(404, "GET", f"events/{event}")
        self.check_fact(client)
        if self.capturing:
            self.capture(client)
        if self.erasing:
            self.finish_erasing(client)

    def finish_erasing(self, client: Client) -> None:
        """Its event may be erased already. It is not found then, and stays so."""
        event = self.erasing
        client.ask("POST", "events/erase", {"scope": SCOPE, "event_ids": [event]})
        client.expect(404, "GET", f"events/{event}")
        self.forget(event)

    def check_fact(self, client: Client) -> None:
        claims = client.expect(200, "POST", "facts/ask", self.claim())["claims"]
        found = [(claim["revision"], [version["value"] for version in claim["versions"]]) for claim in claims]
        revision = found[0][0] if found else 0
        allowed = {self.revision, self.revision + self.changing}
        if revision not in allowed or found not in ([], [(revision, [revision])]):
            raise AssertionError(f"fact {self.number} has {found}, and {self.revision} was confirmed")
        self.revision, self.changing = revision, False

    def check_search(self, address: str) -> None:
        """The newest events are each found once, and an erased one not at all."""
        client = Client(address)
        wanted = {self.stored[event].split()[0]: [event] for event in list(self.stored)[-3:]}
        wanted |= {word: [] for word in list(self.erased.values())[-3:]}
        for word, ids in wanted.items():
            query = {"scope": SCOPE, "query": word, "include": ["events"]}
            for _ in range(300):
                status, reply = client.ask("POST", "recall", query)
                if status == 200 and reply["index"]["up_to_date"]:
                    break
                time.sleep(0.1)
            else:
                raise AssertionError(f"the index never caught up: {status} {reply}")
            found = [event["id"] for event in reply["layers"]["events"]]
            if found != ids:
                raise AssertionError(f"searching {word} found {found}, not {ids}")


def launch(server: Path, data: Path, log) -> subprocess.Popen:
    command = [server, "serve", "--data-dir", data, "--profile", "demo", "--listen", "127.0.0.1:0"]
    # Without the settings of whoever runs this, such as those of a paid embedding model.
    return subprocess.Popen(command, stdout=subprocess.PIPE, stderr=log, text=True, env={"ANVAY_DEMO_TOKEN": TOKEN})


def start(server: Path, data: Path, log) -> tuple[subprocess.Popen, str]:
    process = launch(server, data, log)
    # A server that hangs is killed, which ends the wait for its address.
    limit = threading.Timer(START_SECONDS, process.kill)
    limit.start()
    line = process.stdout.readline()
    limit.cancel()
    if not line.startswith("listening on http://"):
        kill(process)
        raise AssertionError(f"the server did not start: {line!r}, exit {process.returncode}")
    return process, line.strip().removeprefix("listening on http://")


def kill(process: subprocess.Popen) -> None:
    process.kill()
    process.wait()
    process.stdout.close()


def all_of(calls) -> None:
    """Runs them side by side and raises the first failure."""
    with ThreadPoolExecutor(CLIENTS) as pool:
        for done in [pool.submit(*call) for call in calls]:
            done.result()


def work_until_killed(process: subprocess.Popen, address: str, writers: list[Writer], seconds: float) -> None:
    threads = [threading.Thread(target=writer.work, args=(address,)) for writer in writers]
    for thread in threads:
        thread.start()
    time.sleep(seconds)
    ended, killed_at = process.poll(), time.monotonic()
    kill(process)
    for thread in threads:
        thread.join()
    if ended is not None:
        raise AssertionError(f"the server ended by itself with {ended}")
    for writer in writers:
        if writer.failure:
            raise writer.failure
        if writer.lost_at < killed_at:
            raise AssertionError(f"client {writer.number} lost its connection before the server was killed")


def kill_while_starting(server: Path, data: Path, log, seconds: float) -> None:
    process = launch(server, data, log)
    time.sleep(seconds)
    ended = process.poll()
    kill(process)
    if ended is not None:
        raise AssertionError(f"the server ended by itself with {ended} while starting")


def check_export(server: Path, data: Path, folder: Path, writers: list[Writer]) -> None:
    done = subprocess.run([server, "export", "--data-dir", data, "--to", folder], capture_output=True, text=True)
    if done.returncode != 0:
        raise AssertionError(f"the export failed: {done.stderr[-2000:]}")
    lines = (folder / "events.jsonl").read_text().splitlines()
    found = sorted(str(json.loads(line)["event_id"]) for line in lines)
    expected = sorted(event for writer in writers for event in writer.stored)
    if found != expected:
        extra, missing = set(found) - set(expected), set(expected) - set(found)
        raise AssertionError(f"{len(found)} events, {len(expected)} expected; extra {extra}, missing {missing}")


def run(server: Path, folder: Path, minutes: float, seed: int) -> dict:
    chance, data = random.Random(seed), folder / "data"
    writers = [Writer(number, seed) for number in range(CLIENTS)]
    end, kills = time.monotonic() + minutes * 60, 0
    with (folder / "server.log").open("a") as log:
        while time.monotonic() < end or kills < 2:
            process, address = start(server, data, log)
            try:
                all_of((writer.check, address, OLDER // CLIENTS) for writer in writers)
                all_of((writer.check_search, address) for writer in writers)
                work_until_killed(process, address, writers, chance.uniform(0.05, 3))
            finally:
                if process.returncode is None:
                    kill(process)
            kills += 1
            for _ in range(chance.choice((0, 0, 1, 3))):
                kill_while_starting(server, data, log, chance.uniform(0, 0.3))
                kills += 1
        process, address = start(server, data, log)
        try:
            all_of((writer.check, address, 1_000_000) for writer in writers)
            all_of((writer.check_search, address) for writer in writers)
        finally:
            kill(process)
    check_export(server, data, folder / "export", writers)
    return {
        "seed": seed, "kills": kills, "events": sum(len(writer.stored) for writer in writers),
        "erased": sum(len(writer.erased) for writer in writers),
        "changes_of_facts": sum(writer.revision for writer in writers),
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--server", type=Path, required=True)
    parser.add_argument("--minutes", type=float, default=1)
    parser.add_argument("--seed", type=int, default=random.SystemRandom().randrange(2**32))
    parser.add_argument("--output", type=Path, default=Path("target/crashes"), help="where a failed store is kept")
    options = parser.parse_args()
    if not 0 < options.minutes < 24 * 60:
        parser.error("--minutes has to be above 0, and less than a day")
    options.output.mkdir(parents=True, exist_ok=True)
    print(f"[INFO] seed {options.seed}", flush=True)
    left, seed = options.minutes, options.seed
    while left > 0:
        folder = Path(tempfile.mkdtemp(prefix="run-", dir=options.output))
        try:
            result = run(options.server.resolve(), folder, min(left, MOST_MINUTES), seed)
        except BaseException:
            print(f"[ERROR] seed {seed}; the store and the log are in {folder}", file=sys.stderr)
            raise
        subprocess.run(["rm", "-rf", "--", folder], check=True)
        print(json.dumps(result), flush=True)
        left, seed = left - MOST_MINUTES, seed + 1
    print("[OK] nothing was lost, brought back or stored twice")


if __name__ == "__main__":
    main()

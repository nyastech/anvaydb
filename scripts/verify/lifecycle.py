#!/usr/bin/env python3
"""V12b: runs `deploy/single-host` through its life in local Docker, while a client goes on storing events.

Each cycle restarts the server, moves it to another disk with more memory, replaces its token, goes back to the
published release and forward again, starts a second server on the same disk, and moves all to a server elsewhere.
Everything it makes is removed again, except images that it pulled. All data is made up."""

import argparse
import http.client
import json
import re
import shutil
import signal
import socket
import sys
import tempfile
import threading
import time
import traceback
import urllib.error
import urllib.request
from pathlib import Path
from xml.sax.saxutils import quoteattr

from container import CHECKOUT, Lab
from disks import HELPER

RELEASE = "ghcr.io/nyastech/anvaydb@sha256:3f8d6ca4a0368590d5ebf61294498016af7dc4ca3562ac120d09362d8a8a9a28"
COMPOSE = CHECKOUT / "deploy/single-host/compose.yaml"
ACTOR = "agent:prospector"
SCOPE = "org:acme/dept:sales/agent:prospector"
STORE = ("--data-dir", "/data/store")
PATIENCE_SECONDS = 60
PLACES = ("checkpoints", "ledger", "mark")
DOWNTIMES = ("restart_ms", "resize_ms", "rollback_ms", "upgrade_ms", "export_ms")
PROBLEMS = ("lifecycle_lost", "lifecycle_stored_twice", "lifecycle_different", "lifecycle_failed_checks")
CHECKS = ("resent_once", "old_token_refused", "second_refused", "same_history", "same_search", "withdrawn_elsewhere")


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

    def compose(self, *words: str, check: bool = True, project: str = "", address: str = ""):
        settings = {
            "ANVAY_IMAGE": self.image, "ANVAY_DATA": self.data, "ANVAY_ADDRESS": address or self.address,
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

    def container(self, project: str = "") -> str:
        return self.compose("ps", "-aq", project=project).stdout.strip()

    def up(self) -> None:
        self.compose("up", "-d")
        given = int(self.lab.run("inspect", "-f", "{{.HostConfig.Memory}}", self.container()).stdout)
        require(given == int(self.memory.removesuffix("g")) << 30, f"the server has a limit of {given} bytes")
        deadline = time.monotonic() + PATIENCE_SECONDS
        while self.ask("/v1/admin/ready")[0] != 200:
            require(time.monotonic() < deadline, f"not ready: {self.compose('logs', check=False).stdout[-2000:]}")
            time.sleep(0.02)

    def down(self) -> None:
        self.compose("stop")
        code = self.lab.run("inspect", "-f", "{{.State.ExitCode}}", self.container()).stdout.strip()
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
        except (OSError, ValueError, http.client.HTTPException):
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
        self.pause = 0.0
        self.sent: list[tuple[dict, str]] = []
        self.resent, self.resent_once = 0, True
        self.held = threading.Lock()
        # How many were confirmed before the last change.
        self.mark: int | None = None

    def run(self) -> None:
        number = 0
        while not self.ended.is_set():
            text = f"Review {number}: rejected atlas-{number}.example, a directory listing."
            body = {
                "scope": SCOPE, "modality": "feedback", "content": {"kind": "text", "text": text},
                "context": {"observed_at": "2026-12-23T06:00:00Z", "labels": ["review"]}, "idempotency_key": f"review-{number}",
            }
            # Holding it ends only with an answer, so that what is stored is known then.
            with self.held:
                status, reply, deadline = 0, {}, time.monotonic() + PATIENCE_SECONDS
                while status in (0, 503) and not self.ended.is_set() and time.monotonic() < deadline:
                    status, reply = self.host.ask("/v1/experience?wait=captured", body)
                    time.sleep(0.02 if status in (0, 503) else 0)
                if status == 202:
                    self.stored[reply["event_id"]] = text
                    self.sent.append((body, reply["event_id"]))
                    number += 1
            if status != 202 and not self.ended.is_set():
                self.wrong.append((status, reply))
                return
            time.sleep(self.pause or 0.001)

    def goes_on(self, count: int = 5) -> None:
        """Until this many were stored after this."""
        before, deadline = len(self.stored), time.monotonic() + PATIENCE_SECONDS
        while len(self.stored) < before + count:
            require(not self.wrong, f"refused: {self.wrong}")
            require(time.monotonic() < deadline, "nothing is stored any more")
            time.sleep(0.02)
        # As if the answers of the last ones from before the change had been lost.
        mark, self.mark = before if self.mark is None else self.mark, None
        self.resend(self.host, mark)

    def resend(self, host: Host, mark: int) -> None:
        """Sends the last ones before this again, which must not store them again."""
        for body, event in self.sent[max(mark - 5, 0):mark]:
            status, reply = host.ask("/v1/experience?wait=captured", body)
            self.resent += 1
            self.resent_once &= (status, reply.get("event_id"), reply.get("replayed")) == (202, event, True)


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


def search(host: Host, wanted: str) -> list:
    """All that a search finds, in its order, once the index has what was stored last."""
    deadline = time.monotonic() + PATIENCE_SECONDS
    while host.ask(f"/v1/events/{wanted}/status")[1].get("status") != "indexed":
        require(time.monotonic() < deadline, "never indexed")
        time.sleep(0.05)
    asked = {"scope": SCOPE, "query": "atlas-7.example", "include": ["events"]}
    status, reply = host.ask("/v1/recall", asked)
    require(status == 200 and reply["layers"]["events"], f"nothing found: {status} {reply}")
    return [[event["id"], event["text"], event["context"]] for event in reply["layers"]["events"]]


def away(host: Host, client: Client, change) -> float:
    """Milliseconds from the stop until the server is ready after the change."""
    client.mark = len(client.sent)
    began = time.monotonic()
    host.down()
    change()
    host.up()
    return (time.monotonic() - began) * 1000


def cycle(lab: Lab, root: Path, host: Host, client: Client, number: int) -> dict:
    row, resent = {"cycle": number, "stored_before": len(client.stored)}, client.resent
    row["restart_ms"] = away(host, client, lambda: None)
    client.goes_on()

    def resize() -> None:
        host.once("backup", *STORE)
        old, host.data = host.data, host.disk(f"data-{number + 1}")
        host.shell(f"cp -a /host/{old.name}/. /host/{host.data.name}/ && rm -r /host/{old.name}")
        host.memory = "1g" if host.memory == "3g" else "3g"

    row["resize_ms"] = away(host, client, resize)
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

    row["rollback_ms"] = away(host, client, lambda: go_to(RELEASE))
    client.goes_on()
    row["upgrade_ms"] = away(host, client, lambda: go_to(lab.image))
    client.goes_on()

    second = f"{host.project}-second"
    host.compose("up", "-d", "--no-deps", project=second, address=free_address())
    name = host.container(second)
    deadline = time.monotonic() + PATIENCE_SECONDS
    said = ""
    while "owns the data directory" not in said and time.monotonic() < deadline:
        said = lab.run("logs", name).stderr
        time.sleep(0.1)
    row["second_refused"] = "owns the data directory" in said
    # Beside the second one, which Docker starts again and again.
    client.goes_on()
    host.compose("down", project=second)

    # Nothing is stored until both have answered, since a search depends on all that is there.
    with client.held:
        require(not client.wrong, f"refused: {client.wrong}")
        began = time.monotonic()
        host.down()
        stored = dict(client.stored)
        said = host.once("export", *STORE, "--to", f"/host/checkpoints/export-{number}")
        # While it is stopped, since a server that runs also removes files.
        row["disk_bytes"] = int(host.shell(f"du -sk /host/{host.data.name}").split()[0]) * 1024
        row["exported"] = int(re.search(r" with (\d+) events ", said)[1])
        host.up()
        row["export_ms"] = (time.monotonic() - began) * 1000
        other = Host(lab, root, f"elsewhere-{number}")
        host.shell(f"mv /host/checkpoints/export-{number} /host/export-{number}")
        lab.run("run", "--rm", "--network", "none", "-v", f"{root}:/all", HELPER, "sh", "-ec",
                f"mv /all/{host.root.name}/export-{number} /all/{other.root.name}/export")
        other.once("import", "--from", "/host/export", *STORE)
        other.up()
        other.issue()
        other.known_at = host.known_at
        here, lost = answers(host, stored)
        there, _ = answers(other, stored)
        client.resend(host, len(client.sent))
        client.resend(other, len(client.sent))
        row |= {"resent": client.resent - resent, "resent_once": client.resent_once}
        row |= {"stored": len(stored), "lost": lost, "different": sum(here[event] != there[event] for event in stored)}
        row["same_history"] = history(host) == history(other)
        last = list(stored)[-1]
        row["same_search"] = search(host, last) == search(other, last)
        # Tokens do not move with an export.
        row["withdrawn_elsewhere"] = other.ask(f"/v1/events/{last}", token=host.token)[0] == 401
    other.compose("down")
    return row


def refuses_to_start(lab: Lab, root: Path) -> None:
    """V12b-01 to V12b-03: what is missing or wrong is noticed before a store is made."""
    host = Host(lab, root, "unready")

    def refused(why: str, *words: str) -> None:
        done = host.compose(*(words or ("up", "-d")), check=False)
        require(done.returncode != 0 and why in done.stderr, f"not refused for {why!r}: {done.stderr}")

    data, host.data = host.data, host.root / "not-mounted/data"
    refused("bind source path does not exist")
    require(not host.data.exists(), "a folder was made where the disk is missing")
    host.data = data
    settings = host.root / "settings.env"
    text = settings.read_text()
    settings.unlink()
    refused("settings.env")
    settings.write_text(text)
    host.image = ""
    refused("ANVAY_IMAGE")
    require(host.shell("ls -A /host/data-0") == "", "a store was made")
    host.image = lab.image
    host.up()
    host.token = "0" * 64
    require(host.ask(f"/v1/events/{'0' * 8}-0000-7000-8000-{'0' * 12}")[0] == 401, "somebody has access already")
    host.compose("down")


def disk_is_lost(host: Host, client: Client) -> None:
    """V12b-13 and V12b-14: a new disk gets everything from the last checkpoint or from a chosen one."""
    def restore(name: str, *words: str) -> None:
        host.shell(f"rm -r /host/{host.data.name}")
        host.data = host.disk(name)
        host.once("restore", *STORE, *words)
        host.up()
        _, lost = answers(host, client.stored)
        require(lost == 0, f"{lost} events are lost")
        client.resend(host, len(client.sent))
        require(client.resent_once, "an event that was sent again is stored twice")
        history(host)

    def store(key: str) -> str:
        content = {"kind": "text", "text": f"Stored {key}."}
        body = {"scope": SCOPE, "modality": "feedback", "content": content, "idempotency_key": key,
                "context": {"observed_at": "2026-12-23T06:00:00Z", "labels": ["review"]}}
        status, reply = host.ask("/v1/experience?wait=captured", body)
        require(status == 202, f"not stored: {status} {reply}")
        return reply["event_id"]

    host.down()
    before = re.search(r"made checkpoint (\S+)", host.once("backup", *STORE))[1]
    host.up()
    later = store("after-the-upgrade")
    host.down()
    host.once("backup", *STORE)
    restore("data-newest")
    require(host.ask(f"/v1/events/{later}")[0] == 200, "the newest checkpoint was not taken")
    host.down()
    # As after an upgrade that has to be undone.
    host.image = RELEASE
    restore("data-chosen", "--checkpoint", before)
    require(host.ask(f"/v1/events/{later}")[0] == 404, "another checkpoint was taken")


def lifecycle(lab: Lab, root: Path, cycles: int, events: int, rows: list[dict]) -> None:
    """Adds a row for each cycle, also if one of them shows a problem."""
    host = Host(lab, root, "first")
    host.up()
    host.access("new-tenant")
    host.access("grant", "--actor", ACTOR, "--scope", SCOPE, "--action", "capture,lookup,recall,decide")
    host.credential = host.issue()
    client = Client(host)
    client.start()
    try:
        client.goes_on(events)
        client.pause = 0.02
        record_facts(host, next(iter(client.stored)))
        for number in range(cycles):
            rows.append(cycle(lab, root, host, client, number))
            print(json.dumps(rows[-1]), flush=True)
    finally:
        client.ended.set()
        client.join()
    require(not client.wrong, f"refused: {client.wrong}")
    disk_is_lost(host, client)
    told = summary(rows)
    require(not any(told[name] for name in PROBLEMS), f"not as before: {told}")


def clear(lab: Lab, root: Path) -> None:
    for what, remove in (("ps", ("rm", "-f")), ("network", ("network", "rm"))):
        words = ("ps", "-aq") if what == "ps" else ("network", "ls", "-q")
        if names := lab.run(*words, "--filter", f"name={lab.name}", check=False).stdout.split():
            lab.run(*remove, *names, check=False)
    lab.run("run", "--rm", "--network", "none", "-v", f"{root}:/all", HELPER, "sh", "-c", "rm -rf /all/*", check=False)
    shutil.rmtree(root, ignore_errors=True)


def summary(rows: list[dict]) -> dict:
    return {
        "lifecycle_cycles": len(rows),
        "lifecycle_events": max(row["stored"] for row in rows),
        "lifecycle_resent": sum(row["resent"] for row in rows),
        "lifecycle_stored_twice": sum(abs(row["exported"] - row["stored"]) for row in rows),
        "lifecycle_lost": sum(row["lost"] for row in rows),
        "lifecycle_different": sum(row["different"] for row in rows),
        "lifecycle_failed_checks": sum(row[check] is not True for row in rows for check in CHECKS),
        "lifecycle_max_downtime_ms": max(row[name] for row in rows for name in DOWNTIMES),
        "lifecycle_peak_disk_bytes": max(row["disk_bytes"] for row in rows),
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--cycles", type=int, default=5)
    parser.add_argument("--events", type=int, default=2_000, help="how many to store before the first cycle")
    parser.add_argument("--image", help="test this one, which is there already, and keep it")
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=True)
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    lab, rows, cases, failures = Lab(), [], [], 0
    root = Path(tempfile.mkdtemp(prefix="lifecycle-", dir=args.output)).resolve()
    try:
        if args.image:
            lab.image = args.image
        else:
            lab.build()
        lab.run("pull", "-q", RELEASE)
        for name, case in (
            ("v12b_01_02_03_nothing_starts_without_its_disk_settings_or_image", lambda: refuses_to_start(lab, root)),
            ("v12b_04_05_06_07_08_09_10_11_12_13_14_15_nothing_is_lost_in_the_life_of_a_server",
             lambda: lifecycle(lab, root, args.cycles, args.events, rows)),
        ):
            began, failure = time.monotonic(), ""
            try:
                case()
            except Exception:  # Any problem is a failed case, and the other still runs.
                failures += 1
                failure = f"<failure message={quoteattr(traceback.format_exc())}/>"
                traceback.print_exc()
            seconds = time.monotonic() - began
            cases.append(f'<testcase classname="lifecycle" name="{name}" time="{seconds:.3f}">{failure}</testcase>')
    finally:
        clear(lab, root)
        lab.clear() if args.image else lab.clean()
    suite = f'<testsuite name="lifecycle" tests="{len(cases)}" failures="{failures}">{"".join(cases)}</testsuite>'
    (args.output / "tests.xml").write_text(f"<testsuites>{suite}</testsuites>\n")
    if rows:
        report = {"metrics": summary(rows), "lifecycle": rows}
        (args.output / "v12b-metrics.json").write_text(json.dumps(report, indent=2) + "\n")
        print(json.dumps(report["metrics"], indent=2))
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())

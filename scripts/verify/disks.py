"""V11-06 to V11-10: full disks and lost volumes, with the image that `container.py` built.

A disk is a volume in memory with a fixed size. A container beside the server keeps it, and
fills it with one large file that leaves only so much room."""

import json
import tarfile
import time
from collections.abc import Callable
from pathlib import Path

SCOPE = "org:demo/dept:sales/agent:prospector"
HELPER = "busybox@sha256:5b0da975d434fb4475a57a353c505122dffbe8b066b7414a3a4391e20bc41028"
OLD = Path(__file__).resolve().parents[2] / "crates/anvay-storage/tests/fixtures"
OLD_TOKEN = "synthetic-token-of-the-upgrade-tests"
DATA = "/data/store"
PLACES = ("checkpoints", "ledger", "mark")
URLS = tuple(
    word
    for option, place in zip(("backup", "ledger", "mark"), PLACES, strict=True)
    for word in (f"--{option}-url", f"file:///{place}/files")
)
# The least that is allowed. A failed checkpoint is tried again after it.
INTERVAL = ("--backup-interval", "60")
PATIENCE_SECONDS = 150
# Enough for all that RocksDB reserves for its log.
ROOM_MIB = 256


class Disk:
    """One server with its disks, which can be filled and freed."""

    def __init__(self, lab, *, backups: bool = False) -> None:
        self.lab = lab
        names = ("data", *PLACES) if backups else ("data",)
        self.volumes = {name: self.memory(ROOM_MIB) for name in names}
        self.helper = self.hold(self.volumes)
        self.server = ""
        self.backups = backups

    def memory(self, mib: int) -> str:
        owner = f"size={mib}m,uid=65532,gid=65532,mode=700"
        return self.lab.volume("--opt", "type=tmpfs", "--opt", "device=tmpfs", "--opt", f"o={owner}")

    def hold(self, volumes: dict[str, str]) -> str:
        """Without a container that uses it, a volume in memory is empty again."""
        self.lab.made += 1
        name = f"{self.lab.name}-{self.lab.made}"
        self.lab.containers.append(name)
        mounts = [word for place, volume in volumes.items() for word in ("-v", f"{volume}:/{place}")]
        self.lab.run("run", "-d", "--name", name, "--network", "none", *mounts, HELPER, "sleep", "3600")
        for place in volumes:
            if place != "data":
                self.lab.run("exec", name, "install", "-d", "-o", "65532", "-g", "65532", f"/{place}/files")
        return name

    def shell(self, script: str) -> str:
        return self.lab.run("exec", self.helper, "sh", "-ec", script).stdout

    def fill(self, place: str, left_kib: int) -> None:
        free = int(self.shell(f"df -k /{place} | awk 'NR == 2 {{print $4}}'"))
        self.shell(f"dd if=/dev/zero of=/{place}/ballast bs=1k count={free - left_kib} 2>/dev/null")

    def free(self, place: str) -> None:
        self.shell(f"rm /{place}/ballast")

    def mounts(self) -> tuple[str, ...]:
        others = {place: volume for place, volume in self.volumes.items() if place != "data"}
        return tuple(word for place, volume in others.items() for word in ("-v", f"{volume}:/{place}"))

    def launch(self, *command: str) -> str:
        return self.lab.start(self.volumes["data"], options=self.mounts(), command=command)

    def serve(self) -> str:
        urls = (*URLS, *INTERVAL) if self.backups else ()
        self.server = self.launch("serve", "--data-dir", DATA, "--profile", "demo", *urls)
        return self.lab.wait_ready(self.server)

    def kill(self) -> None:
        self.lab.remove(self.server)

    def once(self, *command: str) -> tuple[int, str]:
        """Runs another command to its end. Returns its code and all that it said."""
        name = self.launch(*command)
        until(f"the end of {command[0]}", lambda: not running(self.lab, name))
        code = int(self.lab.run("wait", name).stdout)
        said = self.lab.run("logs", name)
        self.lab.remove(name)
        return code, said.stdout + said.stderr

    def checkpoints(self) -> int:
        return int(self.shell("find /checkpoints/files -name manifest.json | wc -l"))


def require(holds: bool, what: str) -> None:
    if not holds:
        raise AssertionError(what)


def until(what: str, done: Callable[[], bool]) -> None:
    deadline = time.monotonic() + PATIENCE_SECONDS
    while not done():
        require(time.monotonic() < deadline, f"never happened: {what}")
        time.sleep(0.2)


def send(lab, base: str, key: str, text: str) -> tuple[int, dict]:
    body = {
        "scope": SCOPE,
        "modality": "feedback",
        "content": {"kind": "text", "text": text},
        "context": {"observed_at": "2026-12-23T06:00:00Z", "labels": ["review"]},
        "idempotency_key": key,
    }
    return lab.request(base, "/v1/experience?wait=captured", body)


def capture(lab, base: str, key: str, text: str) -> str:
    status, reply = send(lab, base, key, text)
    require(status == 202, f"a capture was refused: {status} {reply}")
    return reply["event_id"]


def require_events(lab, base: str, events: dict[str, str]) -> None:
    for event_id, text in events.items():
        status, found = lab.request(base, f"/v1/events/{event_id}")
        require(status == 200, f"{event_id} is lost: {status}")
        require(text in json.dumps(found), f"{event_id} has another text")


def found(lab, base: str, query: str) -> list[tuple[str, str, str]]:
    body = {"scope": SCOPE, "query": query, "include": ["events"]}
    status, reply = lab.request(base, "/v1/recall", body)
    events = reply["layers"]["events"] if status == 200 else []
    return [(event["id"], event["text"], event["context"]["observed_at"]) for event in events]


def is_ready(lab, base: str) -> bool:
    return lab.request(base, "/v1/admin/ready")[0] == 200


def full_while_capturing(lab) -> None:
    disk = Disk(lab)
    base = disk.serve()
    disk.fill("data", 64)
    confirmed, refused = {}, None
    # What RocksDB has reserved for its log is still free for it.
    for number in range(4_000):
        text = f"Review {number}. " + "directory " * 5_000
        status, reply = send(lab, base, f"key-{number}", text)
        if status != 202:
            refused = (f"key-{number}", text)
            require(status in (500, 503), f"refused with {status} {reply}")
            break
        confirmed[reply["event_id"]] = text
    require(refused is not None and len(confirmed) > 0, "the disk never was full")
    until("not ready", lambda: not is_ready(lab, base))
    require(send(lab, base, "another", "Refused too.")[0] != 202, "stored without room")
    disk.kill()
    disk.free("data")
    base = disk.serve()
    require_events(lab, base, confirmed)
    confirmed[capture(lab, base, *refused)] = refused[1]
    require_events(lab, base, confirmed)
    last = capture(lab, base, "last", "Rejected atlas.example at the end.")
    until("search", lambda: last in [event[0] for event in found(lab, base, "atlas.example")])


def full_during_an_upgrade(lab) -> None:
    told = json.loads((OLD / "phase-5.json").read_text())
    events = {event["id"]: event["text"] for event in told["events"]}
    failed = 0
    token, lab.token = lab.token, OLD_TOKEN
    try:
        for left_kib in (0, 4, 16, 64, 256):
            disk = Disk(lab)
            with tarfile.open(OLD / "phase-5.tar.gz") as archive:
                names = archive.getnames()
            require("FORMAT" in names, "the old store is not whole")
            disk.shell(f"install -d -o 65532 -g 65532 -m 700 {DATA}")
            lab.run("cp", str(OLD / "phase-5.tar.gz"), f"{disk.helper}:/old.tar.gz")
            disk.shell(f"tar -xzf /old.tar.gz -C {DATA} && chown -R 65532:65532 {DATA}")
            before = disk.shell(f"ls {DATA}/db")
            disk.fill("data", left_kib)
            server = disk.launch("serve", "--data-dir", DATA, "--profile", "demo")
            until("a start or its failure", lambda name=server: started(lab, name) is not None)
            changed = disk.shell(f"ls {DATA}/db") != before
            failed += started(lab, server) is False and changed
            lab.remove(server)
            disk.free("data")
            base = disk.serve()
            require_events(lab, base, events)
            capture(lab, base, "after the upgrade", "New here.")
            disk.kill()
    finally:
        lab.token = token
    require(failed >= 1, "no upgrade was stopped after it had begun")


def running(lab, name: str) -> bool:
    return lab.run("inspect", "-f", "{{.State.Running}}", name).stdout.strip() == "true"


def started(lab, name: str) -> bool | None:
    """`None` as long as it is not known."""
    if not running(lab, name):
        return False
    return True if "listening on" in lab.run("logs", name).stdout else None


def full_during_a_backup(lab) -> None:
    disk = Disk(lab, backups=True)
    disk.fill("checkpoints", 64)
    base = disk.serve()
    first = capture(lab, base, "first", "Rejected atlas.example.")
    until("a failed checkpoint", lambda: "could not be made" in lab.run("logs", disk.server).stderr)
    second = capture(lab, base, "second", "Rejected borealis.example.")
    require(disk.checkpoints() == 0, "a checkpoint without all its files")
    disk.free("checkpoints")
    until("a checkpoint", lambda: disk.checkpoints() == 1)
    # An erasure is only done once it is in the ledger too.
    disk.fill("ledger", 0)
    status, erased = lab.request(base, "/v1/events/erase", {"scope": SCOPE, "event_ids": [first]})
    require(status == 202, f"the erasure was refused: {status} {erased}")
    path = f"/v1/erasures/{erased['erasures'][0]}"
    until("an erasure that waits", lambda: lab.request(base, path)[1]["status"] == "recording")
    third = capture(lab, base, "third", "Rejected castor.example.")
    disk.kill()
    # The checkpoint would have a change that the ledger does not have.
    code, said = disk.once("backup", "--data-dir", DATA, *URLS)
    require(code == 1, f"backed up without the ledger: {said}")
    require(disk.checkpoints() == 1, "a checkpoint that the ledger does not reach")
    base = disk.serve()
    require(lab.request(base, path)[1]["status"] != "complete", "complete without the ledger")
    require_events(lab, base, {second: "borealis", third: "castor"})
    disk.free("ledger")
    until("the end of the erasure", lambda: lab.request(base, path)[1]["status"] == "complete")
    require(lab.request(base, f"/v1/events/{first}")[0] == 404, "the erased event is there")
    require_events(lab, base, {second: "borealis", third: "castor"})
    disk.kill()
    code, said = disk.once("backup", "--data-dir", DATA, *URLS)
    require(code == 0, said)
    # What is offered after all this is whole.
    disk.volumes["data"] = lab.volume()
    code, said = disk.once("restore", "--data-dir", DATA, *URLS)
    require(code == 0, said)
    base = disk.serve()
    require(lab.request(base, f"/v1/events/{first}")[0] == 404, "the erased event is back")
    require_events(lab, base, {second: "borealis", third: "castor"})


def full_during_a_restore(lab) -> None:
    disk = Disk(lab, backups=True)
    base = disk.serve()
    # Enough that the files do not fit where little is left.
    events = {}
    for number in range(40):
        text = f"Review {number} of atlas.example. " + " ".join(str(word * number) for word in range(5_000))
        events[capture(lab, base, f"key-{number}", text)] = f"Review {number} of"
    disk.kill()
    code, said = disk.once("backup", "--data-dir", DATA, *URLS)
    require(code == 0, said)
    for left_kib in (0, 16, 256, 1_024):
        new = disk.memory(ROOM_MIB)
        lost, disk.volumes["data"] = disk.volumes["data"], new
        kept, disk.helper = disk.helper, disk.hold({"data": new})
        disk.fill("data", left_kib)
        code, said = disk.once("restore", "--data-dir", DATA, *URLS)
        require(code == 1, f"restored with {left_kib} KiB of room: {said}")
        disk.free("data")
        if disk.shell(f"ls -A {DATA} 2>/dev/null || true"):
            code, said = disk.once("serve", "--data-dir", DATA, "--profile", "demo")
            require(code == 1, "an unfinished restore was opened")
        code, said = disk.once("restore", "--data-dir", DATA, *URLS)
        require(code == 0, said)
        base = disk.serve()
        require_events(lab, base, events)
        disk.kill()
        disk.volumes["data"], disk.helper = lost, kept


def lost_volume(lab) -> None:
    disk = Disk(lab, backups=True)
    # The disk that is lost is a real one. The other places are elsewhere.
    disk.volumes["data"] = lab.volume()
    base = disk.serve()
    text = "Rejected atlas.example because it is a directory listing."
    event_id = capture(lab, base, "demo-review-001", text)
    expected = [(event_id, text, "2026-12-23T06:00:00Z")]
    until("search", lambda: found(lab, base, "directory listing") == expected)
    before = lab.request(base, f"/v1/events/{event_id}")
    disk.kill()
    code, said = disk.once("backup", "--data-dir", DATA, *URLS)
    require(code == 0, said)
    lab.run("volume", "rm", disk.volumes["data"])
    disk.volumes["data"] = lab.volume()
    code, said = disk.once("restore", "--data-dir", DATA, *URLS)
    require(code == 0, said)
    base = disk.serve()
    require(lab.request(base, f"/v1/events/{event_id}") == before, "the lookup differs")
    until("search", lambda: found(lab, base, "directory listing") == expected)
    status, again = send(lab, base, "demo-review-001", text)
    require((status, again["event_id"], again["replayed"]) == (202, event_id, True), "captured twice")


CASES = (
    ("v11_06_a_full_disk_loses_nothing_that_was_confirmed", full_while_capturing),
    ("v11_07_an_upgrade_without_room_ends_with_it", full_during_an_upgrade),
    ("v11_08_full_places_for_backups_stop_only_the_backups", full_during_a_backup),
    ("v11_09_a_restore_without_room_stays_isolated", full_during_a_restore),
    ("v11_10_a_lost_volume_is_restored_to_another", lost_volume),
)

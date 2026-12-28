"""V12a-07 and V12a-12: exports and imports with the image that `container.py` built."""

import json

from disks import DATA, HELPER, ROOM_MIB, SCOPE, Disk, capture, found, require, require_events, until

FILES = "/export/files/shop"
EXPORT = ("export", "--data-dir", DATA, "--to", FILES)
IMPORT = ("import", "--data-dir", DATA, "--from", FILES)
NO_NETWORK = ("--network", "none")


def with_export(lab, mib: int = ROOM_MIB) -> Disk:
    """A server with one more disk, for its export."""
    disk = Disk(lab)
    disk.volumes["export"] = disk.memory(mib)
    disk.helper = disk.hold(disk.volumes)
    return disk


def full_disks(lab) -> None:
    disk = with_export(lab)
    base = disk.serve()
    # Enough that the files do not fit where little is left.
    events = {}
    for number in range(40):
        text = f"Review {number} of atlas.example. " + " ".join(str(word * number) for word in range(5_000))
        events[capture(lab, base, f"key-{number}", text)] = f"Review {number} of"
    disk.kill()
    for left_kib in (0, 16, 256, 800):
        disk.fill("export", left_kib)
        code, said = disk.once(*EXPORT)
        require(code == 1, f"exported with {left_kib} KiB of room: {said}")
        disk.free("export")
        source, disk.volumes["data"] = disk.volumes["data"], lab.volume()
        code, said = disk.once(*IMPORT)
        require(code == 1, "an unfinished export was imported")
        disk.volumes["data"] = source
        disk.shell(f"rm -rf {FILES}")
    # The store is as it was, and the next export ends.
    require_events(lab, disk.serve(), events)
    disk.kill()
    code, said = disk.once(*EXPORT)
    require(code == 0, said)
    for left_kib in (0, 16, 256, 1_024):
        disk.volumes["data"] = disk.memory(ROOM_MIB)
        disk.helper = disk.hold(disk.volumes)
        disk.fill("data", left_kib)
        code, said = disk.once(*IMPORT)
        require(code == 1, f"imported with {left_kib} KiB of room: {said}")
        disk.free("data")
        if disk.shell(f"ls -A {DATA} 2>/dev/null || true"):
            code, said = disk.once("serve", "--data-dir", DATA, "--profile", "demo")
            require(code == 1, "an unfinished import was opened")
        code, said = disk.once(*IMPORT)
        require(code == 0, said)
        require_events(lab, disk.serve(), events)
        disk.kill()


def ask(lab, server: str, path: str, body: dict | None = None) -> dict | None:
    """Asks a server without a network from beside it. `None` if it did not answer well."""
    words = ["wget", "-q", "-O", "-", "--header", f"Authorization: Bearer {lab.token}"]
    if body is not None:
        words += ["--header", "Content-Type: application/json", "--post-data", json.dumps(body)]
    done = lab.run(
        "run", "--rm", "--network", f"container:{server}", HELPER, *words, f"http://127.0.0.1:3141{path}", check=False
    )
    return json.loads(done.stdout) if done.returncode == 0 else None


def without_a_network(lab) -> None:
    disk = with_export(lab)
    base = disk.serve()
    texts = ("Rejected atlas.example because it is a directory listing.", "Another directory listing.")
    for number, text in enumerate(texts):
        capture(lab, base, f"key-{number}", text)
    until("search", lambda: len(found(lab, base, "directory listing")) == len(texts))
    before = found(lab, base, "directory listing")
    disk.kill()
    mounts = (*disk.mounts(), *NO_NETWORK)
    disk.mounts = lambda: mounts
    code, said = disk.once(*EXPORT)
    require(code == 0, said)
    disk.volumes["data"] = lab.volume()
    code, said = disk.once(*IMPORT)
    require(code == 0, said)
    server = disk.launch("serve", "--data-dir", DATA, "--profile", "demo", "--listen", "0.0.0.0:3141")
    query = {"scope": SCOPE, "query": "directory listing", "include": ["events"]}

    def finds_the_same() -> bool:
        reply = ask(lab, server, "/v1/recall", query)
        events = reply["layers"]["events"] if reply else []
        return [(event["id"], event["text"], event["context"]["observed_at"]) for event in events] == before

    until("the same found", finds_the_same)


CASES = (
    ("v12a_07_full_disks_stop_an_export_and_an_import", full_disks),
    ("v12a_12_a_store_moves_and_is_searched_without_a_network", without_a_network),
)

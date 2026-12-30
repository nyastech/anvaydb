"""V13b: moves two tenants from a stand-in for another service to a real AnvayDB server, while the
application goes on. Both fail in the ways that matter. All data is made up.

Needs ANVAY_SERVER (the program), ANVAY_DATA (its store), ANVAY_TENANTS (JSON: tenant ID to token),
ANVAY_SCOPE and ANVAY_REPORT."""

import json
import os
import random
import socket
import sqlite3
import subprocess
import tempfile
import threading
import time
import uuid
from collections import Counter
from pathlib import Path

from anvaydb import Client
from anvaydb.migration import AnvayBackend, Found, Hit, NotReady, Outbox, Shadow

# These match verification/V13b/workload.toml.
HISTORY, LIVE, AFTER, COMPARISONS, KILLS = 200, 800, 100, 50, 3
#: So many of the live ones are written during each of four stages of the move.
MEANWHILE = 50
#: The last one of the history. It is not erased, since the test waits until it can be found.
LAST = str(uuid.UUID(int=1_000_000 + HISTORY - 1))
OLD, NEW = "incumbent", "anvaydb"
SCOPE = os.environ["ANVAY_SCOPE"]
PLACES = ("atlas", "borneo", "cairo", "dakar", "essen", "fargo", "genoa", "haifa")


class ApplicationFailed(Exception):
    """On purpose. Any other error in a write is a real one."""


class WorkerDied(BaseException):
    """As if the process had ended between a request and noting its answer."""


class Faults:
    """Some requests fail before they are carried out, some after, and some workers die."""

    def __init__(self, backend, seed):
        self.backend, self.random = backend, random.Random(seed)
        self.global_ids = getattr(backend, "global_ids", False)
        self.seen, self.down = Counter(), set()

    def __call__(self, action, *words):
        chance = self.random.random()
        if chance < 0.05 or words[0] in self.down:
            self.seen["failed"] += 1
            raise ConnectionError
        answer = getattr(self.backend, action)(*words)
        if chance < 0.10:
            self.seen["answers_lost"] += 1
            raise TimeoutError
        if chance < 0.11:
            self.seen["workers_died"] += 1
            raise WorkerDied
        return answer

    def store(self, *words):
        return self("store", *words)

    def erase(self, *words):
        return self("erase", *words)

    def fetch(self, *words):
        return self.backend.fetch(*words)

    def recall(self, *words):
        return self.backend.recall(*words)


class Incumbent:
    """Stands in for the service that is left. It knows an event by the application's key."""

    def __init__(self):
        self.lock, self.stored, self.times = threading.Lock(), {}, Counter()

    def store(self, tenant, key, event):
        with self.lock:
            self.times[tenant, key] += (tenant, key) not in self.stored
            self.stored[tenant, key] = dict(event)
        return f"mem-{key}"

    def erase(self, tenant, stored_id, scope):
        with self.lock:
            self.stored.pop((tenant, stored_id.removeprefix("mem-")), None)

    def fetch(self, tenant, stored_id):
        with self.lock:
            return self.stored.get((tenant, stored_id.removeprefix("mem-")))

    def recall(self, tenant, scope, query, limit):
        with self.lock:
            found = [Hit(f"mem-{key}", event["scope"]) for (owner, key), event in self.stored.items()
                     if owner == tenant and event["scope"] == scope and query in event["text"]]
        return Found(tuple(found[:limit]))


class Server:
    def __init__(self):
        with socket.socket() as found:
            found.bind(("127.0.0.1", 0))
            self.address = f"127.0.0.1:{found.getsockname()[1]}"
        self.program, self.data, self.process = os.environ["ANVAY_SERVER"], os.environ["ANVAY_DATA"], None

    def start(self):
        words = [self.program, "serve", "--listen", self.address, "--data-dir", self.data]
        self.process = subprocess.Popen(words, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

    def kill(self):
        self.process.kill()
        self.process.wait()

    def events(self, tenant, folder):
        """Everything that the stopped store has of a tenant."""
        words = [self.program, "export", "--data-dir", self.data, "--tenant", tenant, "--to", str(folder)]
        subprocess.run(words, check=True, stdout=subprocess.DEVNULL)
        return [json.loads(line) for line in (folder / "events.jsonl").read_text().splitlines()]


class Move:
    def __init__(self, folder):
        self.tenants = json.loads(os.environ["ANVAY_TENANTS"])
        self.folder, self.path = folder, folder / "app.db"
        self.server = Server()
        clients = {name: Client(f"http://{self.server.address}", token, timeout=3) for name, token in self.tenants.items()}
        self.clients = clients
        self.incumbent = Incumbent()
        self.backends = {OLD: Faults(self.incumbent, 1), NEW: Faults(AnvayBackend(clients, erase_timeout=3), 2)}
        self.ended = threading.Event()
        self.problems, self.kept, self.erased, self.rows = [], {}, {}, {}
        db, box = self.open()
        db.execute("PRAGMA journal_mode = WAL")
        box.create_tables()
        db.execute("CREATE TABLE reviews (tenant TEXT, key TEXT, text TEXT, PRIMARY KEY (tenant, key))")
        db.close()

    def open(self):
        db = sqlite3.connect(self.path, timeout=30)
        # The lease is longer than a request can take, and the waits are short for the test.
        return db, Outbox(db, lease_seconds=8, longest_wait=0.5)

    def guard(self, work, *words):
        def run():
            try:
                work(*words)
            except BaseException as error:
                self.problems.append(repr(error))
        thread = threading.Thread(target=run, daemon=True)
        thread.start()
        return thread

    def worker(self, name):
        while not self.ended.is_set():
            db, box = self.open()
            try:
                while not self.ended.is_set():
                    if not box.deliver(name, self.backends[name], limit=20):
                        time.sleep(0.02)
            except WorkerDied:
                pass
            finally:
                db.close()

    def write(self, tenant, first, count, pause, places=PLACES):
        """Reviews are stored with their items, some transactions fail, and some events are erased."""
        chance = random.Random(f"{first}-{list(self.tenants).index(tenant)}")
        db, box = self.open()
        for number in range(first, first + count):
            key = str(uuid.UUID(int=number + 1))
            text = f"Rejected {chance.choice(places)} for case {number}: they only resell."
            event = {"scope": SCOPE, "text": text, "modality": "feedback", "labels": ["review"],
                     "observed_at": f"2026-12-{number % 28 + 1:02}T06:00:00Z"}
            keeps = chance.random() >= 0.03
            try:
                with db:
                    db.execute("INSERT INTO reviews VALUES (?, ?, ?)", (tenant, key, text))
                    box.enqueue(tenant, key, event)
                    if not keeps:
                        raise ApplicationFailed
                self.kept[tenant][key] = event
            except ApplicationFailed:
                pass
            if keeps and chance.random() < 0.05:
                gone = chance.choice([key for key in list(self.kept[tenant]) if key != LAST])
                with db:
                    db.execute("DELETE FROM reviews WHERE tenant = ? AND key = ?", (tenant, gone))
                    box.erase(tenant, gone)
                self.erased[tenant].add(gone)
                del self.kept[tenant][gone]
            time.sleep(pause)
        db.close()

    def backfill(self, tenant):
        """The old service has history that the application still knows, and one part that it does not."""
        db, box = self.open()
        for number in range(HISTORY):
            key = str(uuid.UUID(int=1_000_000 + number))
            event = {"scope": SCOPE, "text": f"Old review of {PLACES[number % 8]}, case {number}.",
                     "modality": "feedback", "observed_at": "2026-11-02T06:00:00Z", "labels": []}
            stored = self.incumbent.store(tenant, key, event)
            for _ in range(2):  # It can be repeated.
                with db:
                    box.add_history(tenant, key, event, stored={OLD: stored})
            self.kept[tenant][key] = event
        box.close_history(tenant, gaps=["runs before November 2026 are not in the application"])
        db.close()

    def drain(self, box, tenant):
        deadline = time.monotonic() + 60
        for name in self.backends:
            while (status := box.status(tenant, name)).watermark < status.head:
                if time.monotonic() > deadline:
                    raise AssertionError(f"{name} did not catch up: {status}, {box.refused(tenant, name)}")
                time.sleep(0.02)

    def refused_switch(self, box, tenant, to, comparisons, why):
        try:
            box.switch_reads(tenant, to, reason="too early", comparisons=comparisons)
        except NotReady as refused:
            return any(why in reason for reason in refused.reasons)
        return False

    def compare(self, tenant):
        shadow = Shadow(lambda: sqlite3.connect(self.path, timeout=30), self.backends)
        for number in range(COMPARISONS):
            place, asked_at, began = PLACES[number % 8], time.time(), time.monotonic()
            found = self.backends[OLD].recall(tenant, SCOPE, place, 10)
            took_ms = (time.monotonic() - began) * 1000
            shadow.compare(tenant, OLD, NEW, SCOPE, place, found, limit=10, asked_at=asked_at, took_ms=took_ms)
        if not shadow.close(60):
            raise AssertionError("the comparisons did not end")
        return shadow

    def meanwhile(self, tenant, stage, work):
        """Does a part of the move while the application stores and erases. No comparison looks for
        what it stores then, since a hit is unknown for as long as its ID is on the way."""
        first = LIVE - (4 - stage) * MEANWHILE
        writer = self.guard(self.write, tenant, first, MEANWHILE, 0.01, ("a quarry", "a sawmill"))
        try:
            return work()
        finally:
            writer.join()

    def switch(self, box, tenant):
        """As somebody would, who tries until nothing is on the way. What was on the way when the
        check began may be left out of it, and then only another check helps. Returns whether
        those were clean."""
        deadline, clean = time.monotonic() + 60, True
        while True:
            try:
                box.switch_reads(tenant, NEW, reason="move", comparisons=COMPARISONS)
                return clean
            except NotReady as refused:
                if time.monotonic() > deadline or not all("lacks" in reason or "left out" in reason for reason in refused.reasons):
                    raise
                if not any("lacks" in reason for reason in refused.reasons):
                    clean = box.reconcile(tenant, NEW, self.backends[NEW].backend).clean and clean
                time.sleep(0.05)

    def move(self, tenant, early):
        """One tenant moves, and goes back. The other does so at the same time."""
        db, box = self.open()
        self.meanwhile(tenant, 0, lambda: self.backfill(tenant))
        early.append(self.refused_switch(box, tenant, NEW, 0, "was not reconciled lately"))
        self.drain(box, tenant)
        # Nothing was compared yet.
        check = self.meanwhile(tenant, 1, lambda: box.reconcile(tenant, NEW, self.backends[NEW].backend))
        early.append(self.refused_switch(box, tenant, NEW, COMPARISONS, "comparisons were made"))
        stored = db.execute("SELECT d.stored_id FROM memory_deliveries d JOIN memory_items i USING (number) WHERE "
                            "i.tenant = ? AND i.key = ? AND i.kind = 'event' AND backend = ?", (tenant, LAST, NEW))
        self.clients[tenant].wait_until_indexed(stored.fetchone()[0], timeout=60)
        shadow = self.meanwhile(tenant, 2, lambda: self.compare(tenant))
        compared, hits, unauthorized, unknown = db.execute(
            "SELECT COALESCE(SUM(error IS NULL), 0), COALESCE(SUM(hits), 0), COALESCE(SUM(unauthorized), 0), COALESCE(SUM(unknown + serving_unknown), 0) "
            "FROM memory_comparisons WHERE tenant = ?", (tenant,)).fetchone()
        repeated = self.meanwhile(tenant, 3, lambda: self.switch(box, tenant))
        switched = box.route(tenant) == NEW
        # It goes on after the switch, and then the tenant goes back.
        # The old service is away meanwhile.
        self.backends[OLD].down.add(tenant)
        self.write(tenant, LIVE, AFTER, 0)
        early.append(self.refused_switch(box, tenant, OLD, 0, "lacks"))
        self.backends[OLD].down.discard(tenant)
        self.drain(box, tenant)
        back = box.reconcile(tenant, OLD, self.backends[OLD])
        box.switch_reads(tenant, OLD, reason="back", comparisons=0)
        again = box.reconcile(tenant, NEW, self.backends[NEW].backend)
        self.rows[tenant] = {
            "compared": compared, "hits": hits, "unauthorized": unauthorized, "unknown": unknown, "dropped": shadow.dropped + shadow.broken + shadow.unchecked,
            "switched": switched, "went_back": box.route(tenant) == OLD, "early_refused": all(early),
            "checks_clean": check.clean and repeated and back.clean and again.clean,
        }
        db.close()

    def run(self):
        db, box = self.open()
        self.server.start()
        for tenant in self.tenants:
            self.kept[tenant], self.erased[tenant] = {}, set()
            box.enable(tenant, OLD, holds_history=True)
            box.enable(tenant, NEW, holds_history=False)
            box.start_reads(tenant, OLD)
        workers = [self.guard(self.worker, name) for name in (OLD, *[NEW] * 6)]
        writers = [self.guard(self.write, tenant, 0, LIVE - 4 * MEANWHILE, 0.01) for tenant in self.tenants]
        early = {tenant: [self.refused_switch(box, tenant, NEW, 0, "the history is not closed")] for tenant in self.tenants}
        kills = 0
        while kills < KILLS:
            time.sleep(1.5)
            self.server.kill()
            kills += 1
            time.sleep(0.3)
            self.server.start()
        for thread in writers:
            thread.join()
        moves = [self.guard(self.move, tenant, early[tenant]) for tenant in self.tenants]
        for thread in moves:
            thread.join()
        rows = {tenant: self.rows[tenant] for tenant in self.tenants if tenant in self.rows}
        self.ended.set()
        for thread in workers:
            thread.join()
        self.server.kill()
        if self.problems:
            raise AssertionError(self.problems)
        # What the backends really have, without asking the outbox.
        for number, tenant in enumerate(self.tenants):
            rows[tenant] = {"tenant": number} | self.truth(db, tenant) | rows[tenant]
        db.close()
        faults = {name: sum(backend.seen[name] for backend in self.backends.values())
                  for name in ("failed", "answers_lost", "workers_died")}
        return list(rows.values()), {"kills": kills} | faults

    def truth(self, db, tenant):
        kept, erased = self.kept[tenant], self.erased[tenant]
        reviews = {key for (key,) in db.execute("SELECT key FROM reviews WHERE tenant = ? ", (tenant,))}
        history = {key for key in kept if uuid.UUID(key).int > 1_000_000 - 1}
        if reviews != set(kept) - history:
            raise AssertionError("the application itself lost something")
        texts = Counter(event["text"] for event in kept.values())
        there = Counter(event["request"]["content"]["text"] for event in self.server.events(tenant, self.folder / f"export-{tenant}"))
        old = Counter(event["text"] for (owner, _), event in self.incumbent.stored.items() if owner == tenant)
        contents = {key for (key,) in db.execute(
            "SELECT key FROM memory_items WHERE tenant = ? AND kind = 'event' AND event IS NOT NULL", (tenant,))}
        return {
            "kept": len(kept), "erased": len(erased),
            "lost": (texts - there).total() + (texts - old).total(),
            # More than there should be: stored twice, erased and still there, or never committed.
            "extra": (there - texts).total() + (old - texts).total() + len(contents ^ set(kept)),
            "twice": sum(times > 1 for (owner, _), times in self.incumbent.times.items() if owner == tenant),
        }


if __name__ == "__main__":
    began = time.monotonic()
    with tempfile.TemporaryDirectory(dir=Path(os.environ["ANVAY_DATA"]).parent) as folder:
        move = Move(Path(folder))
        try:
            rows, faults = move.run()
        finally:
            if move.server.process:
                move.server.kill()
    report = {"tenants": rows, "faults": faults, "seconds": time.monotonic() - began}
    Path(os.environ["ANVAY_REPORT"]).write_text(json.dumps(report))
    print(json.dumps(report))

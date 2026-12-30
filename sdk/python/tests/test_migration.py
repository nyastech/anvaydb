"""The migration tools against stand-ins for both services. ``move_to_anvaydb.py`` uses a real server."""

import sqlite3
import tempfile
import threading
import time
import unittest
from pathlib import Path

from anvaydb import NotFound
from anvaydb.migration import AnvayBackend, Found, Hit, NotReady, Outbox, Refused, Shadow

OLD, NEW = "old", "new"
SCOPE = "org:acme/dept:sales/agent:prospector"


def event(text, **more):
    return {"scope": SCOPE, "text": text, "observed_at": "2026-12-23T06:00:00Z", **more}


def now():
    return {"limit": 5, "asked_at": time.time(), "took_ms": 3.0}


class Service:
    """A memory service in this process, which can fail in each way that matters."""

    global_ids = True

    def __init__(self):
        self.lock = threading.Lock()
        self.events, self.ids, self.calls = {}, {}, 0
        self.fail_before = self.fail_after = False
        self.refuse, self.answer = set(), None

    def store(self, tenant, key, item):
        self.calls += 1
        if self.fail_before:
            raise ConnectionError("down")
        if key in self.refuse:
            raise Refused("not valid")
        with self.lock:
            stored = self.ids.setdefault((tenant, key), f"m{len(self.ids)}")
            self.events[tenant, stored] = dict(item)
        if self.fail_after:
            raise TimeoutError("the answer was lost")
        return stored

    def erase(self, tenant, stored, scope):
        assert scope == SCOPE
        if self.fail_before:
            raise ConnectionError("down")
        self.events.pop((tenant, stored), None)

    def fetch(self, tenant, stored):
        return self.events.get((tenant, stored))

    def recall(self, tenant, scope, query, limit):
        if self.fail_before:
            raise ConnectionError("down")
        if self.answer is not None:
            return self.answer
        return Found(tuple(
            Hit(stored, item["scope"]) for (owner, stored), item in self.events.items()
            if owner == tenant and item["scope"] == scope and query in item["text"]
        )[:limit])


class Moves(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.path = Path(folder.name) / "app.db"
        self.now = 1000.0
        self.db = self.connect()
        self.addCleanup(self.db.close)
        self.box = Outbox(self.db, clock=lambda: self.now)
        self.box.create_tables()
        self.old, self.new = Service(), Service()
        self.enable("acme")

    def connect(self):
        return sqlite3.connect(self.path, timeout=10)

    def enable(self, tenant):
        self.box.enable(tenant, OLD, holds_history=True)
        self.box.enable(tenant, NEW, holds_history=False)
        self.box.start_reads(tenant, OLD)

    def put(self, key, tenant="acme", stored=None):
        with self.db:
            if stored is not None:
                return self.box.add_history(tenant, key, event(f"note {key}"), stored=stored)
            return self.box.enqueue(tenant, key, event(f"note {key}"))

    def erase(self, key, tenant="acme"):
        with self.db:
            return self.box.erase(tenant, key)

    def deliver(self):
        self.now += 1000
        return self.box.deliver(OLD, self.old), self.box.deliver(NEW, self.new)

    def content(self, key):
        return self.db.execute("SELECT event FROM memory_items WHERE key = ? AND kind = 'event'", (key,)).fetchone()[0]

    def test_01_an_event_is_there_exactly_if_the_transaction_is(self):
        self.db.execute("CREATE TABLE reviews (id TEXT)")
        with self.assertRaises(ZeroDivisionError), self.db:
            self.db.execute("INSERT INTO reviews VALUES ('r1')")
            self.box.enqueue("acme", "r1", event("one"))
            raise ZeroDivisionError
        self.assertEqual(self.deliver(), (0, 0))
        self.assertTrue(self.put("r1"))
        self.assertFalse(self.put("r1"))
        self.assertEqual(self.deliver(), (1, 1))
        with self.assertRaises(ValueError), self.db:
            self.box.enqueue("acme", "r1", event("something else"))
        for wrong in ({"text": "x"}, event("x", data=1), event("x", actor="me"), event("x", observed_at="2026-12-23T06:00:00")):
            with self.assertRaises(ValueError):
                self.box.enqueue("acme", "r2", wrong)
        self.assertFalse(self.db.in_transaction)

    def test_02_nothing_goes_to_a_backend_that_is_not_enabled(self):
        with self.db, self.assertRaises(ValueError):
            self.box.enqueue("globex", "g1", event("secret"))
        # The caller committed all the same.
        self.assertIsNone(self.db.execute("SELECT 1 FROM memory_items").fetchone())
        self.box.enable("globex", OLD, holds_history=True)
        self.put("g1", "globex")
        self.assertEqual(self.deliver(), (1, 0))
        self.assertEqual(self.new.events, {})
        self.box.enable("globex", NEW, holds_history=False)
        self.assertEqual(self.deliver(), (0, 1))

    def test_03_a_backend_that_is_down_does_not_hold_up_the_other(self):
        self.new.fail_before = True
        for number in range(8):
            self.put(f"r{number}")
        self.assertEqual(self.deliver(), (8, 0))
        self.assertEqual(self.new.calls, 3)
        self.assertEqual(self.box.status("acme", OLD).watermark, 8)
        behind = self.box.status("acme", NEW)
        self.assertEqual((behind.waiting, behind.watermark, behind.head), (8, 0, 8))
        self.assertEqual(behind.oldest_waiting_seconds, 1000)
        self.new.fail_before = False
        self.assertEqual(self.deliver(), (0, 8))
        self.assertEqual(self.box.status("acme", NEW).watermark, 8)

    def test_04_a_lost_answer_stores_nothing_twice(self):
        self.new.fail_after = True
        self.put("r1")
        self.assertEqual(self.deliver(), (1, 0))
        # It waits before it tries again.
        self.assertEqual(self.box.deliver(NEW, self.new), 0)
        self.new.fail_after = False
        self.assertEqual(self.deliver(), (0, 1))
        self.assertEqual((len(self.new.events), self.new.calls), (1, 2))

    def test_05_another_worker_goes_on_after_one_died(self):
        class Dies(Service):
            def store(self, *words):
                super().store(*words)
                raise SystemExit

        dying = Dies()
        self.put("r1")
        with self.assertRaises(SystemExit):
            self.box.deliver(NEW, dying)
        self.assertEqual(self.box.deliver(NEW, dying), 0)
        self.new.ids, self.new.events = dying.ids, dying.events
        self.assertEqual(self.deliver(), (1, 1))
        self.assertEqual(len(self.new.events), 1)

    def test_06_what_is_refused_stays_visible(self):
        self.new.refuse = {"r1", "r2"}
        for key in ("r0", "r1", "r2", "r3"):
            self.put(key)
        self.assertEqual(self.deliver(), (4, 4))
        self.assertEqual(self.box.refused("acme", NEW), [("r1", "event", "not valid"), ("r2", "event", "not valid")])
        self.assertEqual(self.box.status("acme", NEW).watermark, 1)
        self.assertEqual(self.deliver(), (0, 0))
        self.new.refuse = {"r2"}
        self.assertEqual(self.box.retry("acme", NEW), 2)
        self.deliver()
        self.box.skip("acme", NEW, "r2", reason="too large")
        with self.assertRaises(LookupError):
            self.box.skip("acme", NEW, "r3", reason="it is there")
        status = self.box.status("acme", NEW)
        self.assertEqual((status.refused, status.skipped, status.watermark), (0, 1, 4))

    def test_07_history_goes_only_where_it_is_missing(self):
        stored = self.old.store("acme", "h1", event("note h1"))
        self.put("h1", stored={OLD: stored})
        self.put("h1", stored={OLD: stored})
        # An event can also be there before its history is read.
        self.put("h2")
        self.put("h2", stored={OLD: self.old.store("acme", "h2", event("note h2"))})
        self.assertEqual(self.deliver(), (0, 2))
        self.box.close_history("acme", gaps=["runs before May"])
        self.assertTrue(self.box.reconcile("acme", OLD, self.old).clean)
        self.assertTrue(self.box.reconcile("acme", NEW, self.new).clean)

    def test_08_an_erasure_reaches_each_copy(self):
        self.put("never sent")
        self.erase("never sent")
        self.assertIsNone(self.box.reconcile("acme", NEW, self.new).checked or None)
        self.deliver()
        self.assertEqual((self.old.calls, self.new.calls), (0, 0))
        self.assertIsNone(self.content("never sent"))

        self.new.fail_after = True
        self.put("unsure")
        self.deliver()
        self.erase("unsure")
        self.deliver()
        self.assertEqual(len(self.new.events), 1)
        self.assertIsNotNone(self.content("unsure"))
        self.new.fail_after = False
        # First the event, to learn its ID, and then the erasure.
        self.assertEqual(self.deliver(), (0, 2))
        self.assertEqual((self.new.events, self.old.events), ({}, {}))
        self.assertIsNone(self.content("unsure"))
        self.assertFalse(self.put("unsure"))
        self.assertFalse(self.erase("unsure"))

        self.new.refuse = {"refused"}
        self.put("refused")
        self.deliver()
        self.erase("refused")
        self.deliver()
        self.assertIsNone(self.content("refused"))

        # The old service may have it from before.
        self.erase("unknown")
        self.deliver()
        self.assertEqual([row[:2] for row in self.box.refused("acme", OLD)], [("unknown", "erase")])
        self.assertEqual(self.box.refused("acme", NEW), [])
        self.box.skip("acme", OLD, "unknown", reason="erased by hand")
        self.assertFalse(self.put("unknown"))
        for name in (OLD, NEW):
            status = self.box.status("acme", name)
            self.assertEqual(status.watermark, status.head)

    def test_09_a_check_finds_what_differs(self):
        for key in ("a", "b", "c", "d"):
            self.put(key)
        self.deliver()
        self.erase("d")
        self.deliver()
        ids = {key: stored for (_, key), stored in self.new.ids.items()}
        self.assertEqual(self.box.reconcile("acme", NEW, self.new).checked, 4)
        del self.new.events["acme", ids["a"]]
        self.new.events["acme", ids["b"]]["text"] = "changed"
        self.new.events["acme", ids["d"]] = event("note d")
        found = self.box.reconcile("acme", NEW, self.new, repair=True)
        self.assertEqual((found.missing, found.different, found.left_over), (("a",), ("b",), ("d",)))
        self.assertFalse(found.clean)
        # A check that stops early hides nothing.
        early = self.box.reconcile("acme", NEW, self.new)
        self.assertEqual((early.watermark, early.checked, early.clean), (0, 2, False))
        self.assertEqual(self.deliver(), (0, 2))
        found = self.box.reconcile("acme", NEW, self.new)
        self.assertEqual((found.missing, found.different, found.left_over, found.unsolved), ((), ("b",), (), 1))
        self.assertEqual(self.box.accept_differences("acme", NEW, reason="labels are not kept"), ["b"])
        self.assertTrue(self.box.reconcile("acme", NEW, self.new).clean)
        # The same moment and labels, written differently.
        self.new.events["acme", ids["c"]] |= {"observed_at": "2026-12-23T07:00:00.0+01:00", "labels": []}
        self.assertNotIn("c", self.box.reconcile("acme", NEW, self.new).different)

    def shadow(self, **options):
        return Shadow(self.connect, {OLD: self.old, NEW: self.new}, **options)

    def comparisons(self):
        return self.db.execute(
            "SELECT error, overlap, unauthorized, unknown FROM memory_comparisons ORDER BY id").fetchall()

    def test_10_a_comparison_never_disturbs_the_application(self):
        self.put("r1")
        self.put("r2")
        self.deliver()
        shadow = self.shadow()
        served = self.old.recall("acme", SCOPE, "note", 5)
        shadow.compare("acme", OLD, NEW, SCOPE, "note", served, **now())
        ids = {key: stored for (_, key), stored in self.new.ids.items()}
        self.new.answer = Found((Hit(ids["r1"], SCOPE), Hit("strange", SCOPE)), cost=0.5)
        shadow.close()
        self.assertIsNone(self.comparisons()[0][0])
        shadow = self.shadow()
        shadow.compare("acme", OLD, NEW, SCOPE, "note", served, **now())
        self.assertTrue(shadow.close())
        self.assertEqual(self.comparisons()[-1], (None, 0.5, 0, 1))
        self.new.fail_before = True
        shadow = self.shadow()
        shadow.compare("acme", OLD, NEW, SCOPE, "note", served, **now())
        shadow.close()
        self.assertEqual(self.comparisons()[-1], ("ConnectionError", None, 0, 0))
        self.assertEqual(shadow.broken, 0)

        entered, go_on = threading.Event(), threading.Event()

        class Hangs(Service):
            def recall(self, *words):
                entered.set()
                go_on.wait(10)
                return Found(())

        self.new = Hangs()
        shadow = self.shadow(waiting=1)
        began = time.monotonic()
        shadow.compare("acme", OLD, NEW, SCOPE, "note", served, **now())
        entered.wait(10)
        shadow.compare("acme", OLD, NEW, SCOPE, "note", served, **now())
        shadow.compare("acme", OLD, NEW, SCOPE, "note", served, **now())
        self.assertLess(time.monotonic() - began, 5)
        while not shadow.dropped and time.monotonic() - began < 10:
            time.sleep(0.01)
        self.assertEqual(shadow.dropped, 1)
        go_on.set()
        shadow.close()
        self.assertEqual(self.box.route("acme"), OLD)
        dump = "\n".join(str(row) for row in self.db.execute("SELECT * FROM memory_comparisons"))
        self.assertNotIn("note", dump)

    def test_11_a_hit_that_is_not_allowed_blocks_or_stops_reads(self):
        self.enable("globex")
        self.put("r1")
        self.put("secret", "globex")
        self.put("gone")
        self.deliver()
        self.erase("gone")
        self.deliver()
        self.box.close_history("acme", gaps=[])
        self.box.reconcile("acme", NEW, self.new)
        served = self.old.recall("acme", SCOPE, "note", 5)
        ids = {key: stored for (_, key), stored in self.new.ids.items()}
        for hit in (Hit(ids["secret"], SCOPE), Hit(ids["gone"], SCOPE), Hit("x", "org:acme/dept:legal")):
            self.new.answer = Found((hit,))
            shadow = self.shadow()
            shadow.compare("acme", OLD, NEW, SCOPE, "note", served, **now())
            shadow.close()
            self.assertEqual(self.comparisons()[-1][2], 1)
        self.assertEqual(self.box.route("acme"), OLD)
        with self.assertRaises(NotReady) as refused:
            self.box.switch_reads("acme", NEW, reason="move", comparisons=1)
        self.assertEqual(refused.exception.reasons, ["new returned 3 hits that acme may not see"])

        self.new.answer = None
        # A scope that the caller named is fine.
        shadow = self.shadow()
        shadow.compare("acme", OLD, NEW, SCOPE, "x", Found((Hit("y", "org:acme"),)), **now(), also_allowed=["org:acme"])
        shadow.close()
        self.assertEqual(self.box.route("acme"), OLD)
        # But not from the other, since that was not asked for it.
        self.new.answer = Found((Hit("y", "org:acme"),))
        shadow = self.shadow()
        shadow.compare("acme", OLD, NEW, SCOPE, "x", Found(()), **now(), also_allowed=["org:acme"])
        shadow.close()
        self.assertEqual(self.comparisons()[-1][2], 1)
        self.new.answer = None
        shadow = self.shadow()
        shadow.compare("acme", OLD, NEW, SCOPE, "x", Found((Hit("y", "org:acme"),)), **now())
        shadow.close()
        self.assertIsNone(self.box.route("acme"))
        self.assertEqual(self.box.route("globex"), OLD)

    def test_12_reads_are_not_switched_too_early(self):
        def reasons(comparisons=0):
            with self.assertRaises(NotReady) as refused:
                self.box.switch_reads("acme", NEW, reason="move", comparisons=comparisons)
            return refused.exception.reasons

        self.put("r1")
        self.assertEqual(reasons(1), [
            "new lacks 1 waiting and 0 refused items", "the history is not closed",
            "new was not reconciled lately", "only 0 of 1 comparisons were made",
        ])
        self.deliver()
        self.box.reconcile("acme", NEW, self.new)
        self.put("r2")
        self.deliver()
        self.box.close_history("acme", gaps=[])
        self.assertEqual(reasons(), ["new was not reconciled lately"])
        self.new.events.clear()
        self.box.reconcile("acme", NEW, self.new, repair=True)
        self.assertEqual(reasons(), ["new lacks 2 waiting and 0 refused items", "new has 2 problems that a check found"])
        self.deliver()
        self.box.reconcile("acme", NEW, self.new)
        self.now += 4000
        self.assertEqual(reasons(), ["new was not reconciled lately"])
        self.box.reconcile("acme", NEW, self.new)
        self.box.switch_reads("acme", NEW, reason="move", comparisons=0)
        self.assertEqual(self.box.route("acme"), NEW)
        with self.assertRaises(NotReady):
            self.box.switch_reads("acme", "other", reason="typo", comparisons=0)

    def test_13_going_back_needs_all_that_was_written_since(self):
        self.box.close_history("acme", gaps=[])
        self.put("r1")
        self.deliver()
        self.box.reconcile("acme", NEW, self.new)
        self.box.switch_reads("acme", NEW, reason="move", comparisons=0)
        self.old.fail_before = True
        self.put("r2")
        self.deliver()
        self.box.stop_reads("acme", reason="incident")
        self.assertIsNone(self.box.route("acme"))
        self.box.reconcile("acme", OLD, self.old)
        with self.assertRaises(NotReady) as refused:
            self.box.switch_reads("acme", OLD, reason="back", comparisons=0)
        self.assertEqual(refused.exception.reasons, ["old lacks 1 waiting and 0 refused items"])
        self.old.fail_before = False
        self.deliver()
        # What arrived before a check has to be in it, also if a later check stopped early.
        self.now += 1
        self.db.execute("UPDATE memory_checks SET started_at = ?", (self.now,))
        self.db.commit()
        with self.assertRaises(NotReady) as refused:
            self.box.switch_reads("acme", OLD, reason="back", comparisons=0)
        self.assertEqual(refused.exception.reasons, ["the last check of old left out 1 events"])
        self.box.reconcile("acme", OLD, self.old)
        self.box.switch_reads("acme", OLD, reason="back", comparisons=0)
        self.assertEqual(len(self.old.recall("acme", SCOPE, "note", 9).hits), 2)

    def test_14_a_backend_is_left_only_when_nothing_depends_on_it(self):
        self.put("r1")
        self.deliver()
        with self.assertRaises(ValueError):
            self.box.disable("acme", OLD)
        self.new.fail_before = True
        self.erase("r1")
        self.deliver()
        with self.assertRaises(ValueError):
            self.box.disable("acme", NEW)
        self.new.fail_before = False
        self.deliver()
        self.put("r2")
        self.deliver()
        self.put("r3")
        self.box.disable("acme", NEW)
        self.assertEqual(self.deliver(), (1, 0))
        # What was erased meanwhile is erased if it comes back.
        self.erase("r2")
        self.assertEqual(self.deliver(), (1, 0))
        self.assertIsNotNone(self.new.fetch("acme", self.new.ids["acme", "r2"]))
        self.box.enable("acme", NEW, holds_history=False)
        self.assertEqual(self.deliver(), (0, 2))
        self.assertIsNone(self.new.fetch("acme", self.new.ids["acme", "r2"]))
        self.assertIn(("acme", "r3"), self.new.ids)

        # It may have this one, but nobody knows the ID.
        self.new.fail_after = True
        self.put("r4")
        self.deliver()
        self.box.disable("acme", NEW)
        self.erase("r4")
        self.new.fail_after = False
        self.box.enable("acme", NEW, holds_history=False)
        self.deliver()
        self.assertEqual([row[:2] for row in self.box.refused("acme", NEW)], [("r4", "erase")])

    def test_08_history_that_comes_late_does_not_bring_an_event_back(self):
        other = self.connect()
        self.addCleanup(other.close)
        result = []
        self.db.execute("BEGIN IMMEDIATE")
        self.box.erase("acme", "h1")

        def backfill():
            db = self.connect()
            with db:
                result.append(Outbox(db).add_history("acme", "h1", event("note h1"), stored={OLD: "m9"}))
            db.close()

        thread = threading.Thread(target=backfill)
        thread.start()
        time.sleep(0.2)
        self.db.commit()
        thread.join()
        self.assertEqual(result, [False])
        # Without a transaction, both statements would count at once.
        loose = sqlite3.connect(self.path, isolation_level=None)
        self.addCleanup(loose.close)
        with self.assertRaises(RuntimeError):
            Outbox(loose).enqueue("acme", "x", event("x"))

    def test_08_a_worker_that_is_too_late_leaves_no_copy(self):
        stalled, go_on = threading.Event(), threading.Event()
        service = self.new

        class Stalls(Service):
            def store(self, tenant, key, item):
                stalled.set()
                go_on.wait(10)
                # The service forgot the key with the event.
                service.events[tenant, "late"] = dict(item)
                return "late"

        def late():
            db = self.connect()
            Outbox(db, clock=lambda: self.now).deliver(NEW, Stalls(), limit=1)
            db.close()

        self.put("r1")
        thread = threading.Thread(target=late)
        thread.start()
        stalled.wait(10)
        self.deliver()
        self.erase("r1")
        self.deliver()
        self.assertEqual(service.events, {})
        go_on.set()
        thread.join()
        self.assertEqual(len(service.events), 1)
        self.assertEqual(self.deliver(), (0, 1))
        self.assertEqual(service.events, {})

    def test_08_an_erasure_that_was_overtaken_is_repeated(self):
        stalled, erased, noted = threading.Event(), threading.Event(), threading.Event()
        service = self.new

        class Stalls(Service):
            def store(self, tenant, key, item):
                stalled.set()
                erased.wait(10)
                service.events[tenant, "late"] = dict(item)
                return "late"

        def late():
            db = self.connect()
            Outbox(db, clock=lambda: self.now).deliver(NEW, Stalls(), limit=1)
            db.close()
            noted.set()

        self.put("r1")
        threading.Thread(target=late).start()
        stalled.wait(10)
        self.deliver()
        self.erase("r1")
        plain = service.erase

        def erase(*words):
            # The late worker stores it after this, and before the erasure is noted.
            plain(*words)
            erased.set()
            noted.wait(10)

        service.erase = erase
        self.now += 1000
        self.box.deliver(NEW, service, limit=1)
        self.assertEqual(len(service.events), 1)
        self.assertEqual(self.deliver()[1], 1)
        self.assertEqual(service.events, {})

    def test_08_an_event_that_may_be_there_is_erased_by_hand(self):
        class Taken(Service):
            def store(self, *words):
                raise Refused("409 IDEMPOTENCY_KEY_TAKEN", may_be_stored=True)

        self.new = Taken()
        self.put("r1")
        self.deliver()
        self.erase("r1")
        self.deliver()
        self.assertEqual([row[:2] for row in self.box.refused("acme", NEW)], [("r1", "erase")])

    def test_08_a_doubt_stays_until_there_is_an_id(self):
        self.new.fail_after = True
        self.put("r1")
        self.deliver()
        self.new.fail_after, self.new.refuse = False, {"r1"}
        self.deliver()
        self.box.retry("acme", NEW)
        self.deliver()
        self.erase("r1")
        self.deliver()
        self.assertEqual([row[:2] for row in self.box.refused("acme", NEW)], [("r1", "erase")])
        # Without a doubt, there is nothing to do.
        self.new.refuse = {"r2"}
        self.put("r2")
        self.deliver()
        self.erase("r2")
        self.deliver()
        self.assertEqual(len(self.box.refused("acme", NEW)), 1)

    def test_08_an_erasure_cancels_a_repair(self):
        self.put("r1")
        self.deliver()
        self.new.events.clear()
        self.box.reconcile("acme", NEW, self.new, repair=True)
        self.erase("r1")
        self.assertEqual(self.deliver(), (1, 1))
        self.assertEqual((self.new.calls, self.new.events), (1, {}))
        self.assertTrue(self.box.reconcile("acme", NEW, self.new).clean)

    def test_14_a_late_worker_wakes_no_disabled_backend(self):
        stalled, go_on = threading.Event(), threading.Event()
        service = self.new

        class Stalls(Service):
            def store(self, tenant, key, item):
                stalled.set()
                go_on.wait(10)
                service.events[tenant, "late"] = dict(item)
                return "late"

        def late():
            db = self.connect()
            Outbox(db, clock=lambda: self.now).deliver(NEW, Stalls(), limit=1)
            db.close()

        self.put("r1")
        thread = threading.Thread(target=late)
        thread.start()
        stalled.wait(10)
        self.deliver()
        self.erase("r1")
        self.deliver()
        self.box.disable("acme", NEW)
        go_on.set()
        thread.join()
        self.assertEqual(self.deliver()[1], 0)
        self.box.enable("acme", NEW, holds_history=False)
        self.assertEqual(self.deliver()[1], 1)
        self.assertEqual(service.events, {})

    def test_09_what_cannot_be_read_is_different(self):
        with self.assertRaises(ValueError):
            self.box.enqueue("acme", "r1", event("x", observed_at="2026-12-23T06:00:00.1234561Z"))
        with self.db:
            self.box.enqueue("acme", "r1", event("x", observed_at="2026-12-23T06:00:00.1234560Z"))
        self.deliver()
        self.new.events["acme", "m0"]["observed_at"] = "2026-12-23T06:00:00.1234569Z"
        self.assertEqual(self.box.reconcile("acme", NEW, self.new).different, ("r1",))

    def test_08_a_known_id_is_used_after_a_repair_was_refused(self):
        for skip in (False, True):
            key = f"r{skip}"
            self.new.refuse = set()
            self.put(key)
            self.deliver()
            stored = self.new.ids["acme", key]
            hidden = self.new.events.pop(("acme", stored))
            self.box.reconcile("acme", NEW, self.new, repair=True)
            self.new.refuse = {key}
            self.deliver()
            if skip:
                self.box.skip("acme", NEW, key, reason="it is gone")
            # It was only not visible for a while.
            self.new.events["acme", stored] = hidden
            self.erase(key)
            self.deliver()
            self.assertEqual(self.new.events, {})

    def test_08_a_repair_in_doubt_is_erased_by_hand(self):
        self.put("r1")
        self.deliver()
        self.new.events.clear()
        self.new.ids.clear()
        self.new.ids["acme", "other"] = "m0"
        self.box.reconcile("acme", NEW, self.new, repair=True)
        self.new.fail_after = True
        self.deliver()
        self.new.fail_after, self.new.refuse = False, {"r1"}
        self.deliver()
        self.erase("r1")
        self.deliver()
        self.assertEqual(len(self.new.events), 1)
        self.assertEqual([row[:2] for row in self.box.refused("acme", NEW)], [("r1", "erase")])

    def copied(self):
        """An erased event with a second ID that a late worker told."""
        self.put("r1")
        self.deliver()
        self.erase("r1")
        self.deliver()
        self.add_copy(self.db)

    def add_copy(self, db):
        with db:
            db.execute("INSERT INTO memory_copies SELECT number, 'new', 'copy' FROM memory_items WHERE kind = 'event'")
            db.execute("UPDATE memory_deliveries SET state = 'waiting', next_at = 0, attempts = attempts + 1 WHERE backend = 'new' "
                       "AND number = (SELECT number FROM memory_items WHERE kind = 'erase')")

    def test_11_a_hit_with_another_id_of_an_erased_event_is_wrong(self):
        self.copied()
        self.new.answer = Found((Hit("copy", SCOPE),))
        shadow = self.shadow()
        shadow.compare("acme", OLD, NEW, SCOPE, "x", Found(()), **now())
        shadow.close()
        self.assertEqual(self.comparisons()[-1][2:], (1, 0))
        # Also after a check found that it is gone.
        self.deliver()
        self.assertTrue(self.box.reconcile("acme", NEW, self.new).clean)
        shadow = self.shadow()
        shadow.compare("acme", OLD, NEW, SCOPE, "x", Found(()), **now())
        shadow.close()
        self.assertEqual(self.comparisons()[-1][2:], (1, 0))

    def test_09_a_copy_that_is_told_during_a_check_is_not_forgotten(self):
        self.put("r1")
        self.deliver()
        self.erase("r1")
        self.deliver()
        test = self

        class Told(Service):
            def fetch(self, *words):
                db = test.connect()
                test.add_copy(db)
                db.close()
                test.new.events["acme", "copy"] = event("note r1")
                return None

        self.assertEqual(self.box.reconcile("acme", NEW, Told()).checked, 0)
        self.deliver()
        self.assertEqual(self.new.events, {})

    def test_08_the_id_from_before_a_repair_is_erased_too(self):
        self.put("r1")
        self.deliver()
        hidden = self.new.events.pop(("acme", "m0"))
        self.new.ids = {("acme", "other"): "m0"}
        self.box.reconcile("acme", NEW, self.new, repair=True)
        self.deliver()
        # The first one was only not visible for a while.
        self.new.events["acme", "m0"] = hidden
        self.assertEqual(len(self.new.events), 2)
        self.erase("r1")
        self.deliver()
        self.assertEqual(self.new.events, {})

    def test_10_the_other_is_asked_for_as_many(self):
        asked = []
        self.new.recall = lambda *words: asked.append(words[-1]) or Found(())
        shadow = self.shadow()
        shadow.compare("acme", OLD, NEW, SCOPE, "x", Found(()), **now() | {"limit": 20})
        shadow.close()
        self.assertEqual(asked, [20])

    def test_05_other_kinds_of_connections(self):
        loose = sqlite3.connect(self.path, isolation_level=None)
        self.addCleanup(loose.close)
        connections = [loose]
        if hasattr(loose, "autocommit"):
            connections.append(sqlite3.connect(self.path, autocommit=True))
            self.addCleanup(connections[-1].close)
            strict = sqlite3.connect(self.path, autocommit=False)
            self.addCleanup(strict.close)
            with self.assertRaises(ValueError):
                Outbox(strict)
        for number, db in enumerate(connections):
            box = Outbox(db)
            db.execute("BEGIN")
            box.enqueue("acme", f"r{number}", event("x"))
            db.execute("COMMIT")
            self.assertEqual(box.deliver(NEW, self.new), 1)
            self.assertFalse(db.in_transaction)

    def test_07_two_ids_of_one_event_are_both_erased(self):
        for stored in ("a", "b", "c"):
            self.old.events["acme", stored] = event("note h1")
        self.put("h1", stored={OLD: "a"})
        self.put("h1", stored={OLD: "b"})
        self.erase("h1")
        self.deliver()
        self.assertEqual(list(self.old.events), [("acme", "c")])
        # This one was found only after the erasure.
        self.assertFalse(self.put("h1", stored={OLD: "c"}))
        self.deliver()
        self.assertEqual(self.old.events, {})
        self.assertFalse(self.put("h1", stored={OLD: "c"}))
        self.assertEqual(self.deliver(), (0, 0))

    def test_09_a_check_that_was_overtaken_does_not_count(self):
        self.put("r1")
        self.deliver()
        test = self

        class Overtaken(Service):
            def fetch(self, *words):
                found = test.new.events.pop(("acme", "m0"))
                db = test.connect()
                other = Outbox(db, clock=lambda: test.now)
                other.reconcile("acme", NEW, test.new, repair=True)
                test.now += 1000
                other.deliver(NEW, test.new)
                db.close()
                return found

        with self.assertRaises(RuntimeError):
            self.box.reconcile("acme", NEW, Overtaken())
        self.assertEqual(self.box._unsolved("acme", NEW), 1)

    def test_07_history_without_an_id_is_erased_too(self):
        for wrong in ({}, {"typo": "m1"}, {OLD: "m1", NEW: "m2"}):
            with self.assertRaises(ValueError):
                self.box.add_history("acme", "h1", event("note h1"), stored=wrong)
        self.old.store("acme", "h1", event("note h1"))
        self.put("h1", stored={OLD: None})
        self.erase("h1")
        self.assertEqual(self.deliver()[0], 2)
        self.assertEqual((self.old.events, self.new.calls), ({}, 0))
        # The same if the service does not take it again.
        self.old.store("acme", "h2", event("note h2"))
        self.old.refuse = {"h2"}
        self.put("h2", stored={OLD: None})
        self.deliver()
        self.erase("h2")
        self.deliver()
        self.assertEqual([row[:2] for row in self.box.refused("acme", OLD)], [("h2", "erase")])

    def test_07_history_from_before_its_service_was_enabled_is_erased_too(self):
        self.box.enable("beta", NEW, holds_history=False)
        self.old.store("beta", "h1", event("note h1"))
        self.put("h1", "beta", stored={})
        self.box.enable("beta", OLD, holds_history=True)
        self.erase("h1", "beta")
        self.deliver()
        self.assertEqual((self.old.events, self.box.refused("beta", OLD)), ({}, []))

    def test_07_an_id_is_used_if_its_event_was_erased_before_its_service_was_enabled(self):
        self.box.enable("beta", NEW, holds_history=False)
        self.put("h1", "beta", stored={})
        self.erase("h1", "beta")
        self.deliver()
        self.box.enable("beta", OLD, holds_history=True)
        self.old.events["beta", "a"] = event("note h1")
        self.put("h1", "beta", stored={OLD: "a"})
        self.deliver()
        self.assertEqual((self.old.events, self.box.refused("beta", OLD)), ({}, []))

    def test_07_an_id_that_becomes_known_ends_the_doubt(self):
        self.old.events["acme", "a"] = event("note h1")
        self.put("h1", stored={OLD: None})
        self.put("h1", stored={OLD: "a"})
        self.erase("h1")
        self.deliver()
        self.assertEqual((self.old.events, self.box.refused("acme", OLD)), ({}, []))

    def test_08_an_id_that_comes_late_is_kept_while_another_worker_sends(self):
        self.put("r1")
        test = self

        class Slow(Service):
            """Its first answer takes longer than the lease. Another worker begins meanwhile, and fails."""

            def store(self, tenant, key, item):
                self.calls += 1
                if self.calls > 1:
                    raise ConnectionError("down")
                self.events[tenant, "first"] = dict(item)
                test.now += 1000
                db = test.connect()
                other = Outbox(db, clock=lambda: test.now)
                other.deliver(NEW, self, limit=1)
                with db:
                    other.erase("acme", "r1")
                db.close()
                return "first"

        slow = Slow()
        self.box.deliver(NEW, slow, limit=1)

        def refuses(*words):
            raise Refused("not valid")

        slow.store = refuses
        self.now += 1000
        self.box.deliver(NEW, slow)
        self.assertEqual(slow.events, {})

    def test_07_no_service_is_enabled_while_history_is_added(self):
        test = self

        class Enables(Outbox):
            """Another process enables a service right after this one looked which there are."""

            def backends(self, tenant):
                found = super().backends(tenant)
                if OLD not in found:
                    db = sqlite3.connect(test.path, timeout=0)
                    try:
                        Outbox(db).enable(tenant, OLD, holds_history=True)
                    except sqlite3.OperationalError:
                        pass
                    finally:
                        db.close()
                return found

        self.box.enable("beta", NEW, holds_history=False)
        self.old.events["beta", "a"] = event("note h1")
        with self.db:
            Enables(self.db).add_history("beta", "h1", event("note h1"), stored={})
        self.assertEqual(self.box.backends("beta"), {NEW: False})

    def test_08_a_lease_begins_once_the_database_is_free(self):
        self.put("r1")
        own = self.box._own

        def waits():
            self.now += 500
            return own()

        self.box._own = waits
        row = self.box._claim(NEW, [])
        self.assertIsNotNone(row)
        until = self.db.execute("SELECT next_at FROM memory_deliveries WHERE backend = ?", (NEW,)).fetchone()[0]
        self.assertEqual(until, self.now + 120)

    def test_07_an_id_ends_the_doubt_also_after_the_erasure(self):
        for order in ((None, "a"), ("a", None)):
            with self.subTest(order=order):
                key = f"h{order}"
                self.old.events["acme", "a"] = event("note")
                self.erase(key)
                for stored in order:
                    self.put(key, stored={OLD: stored})
                    self.deliver()
                self.assertEqual((self.old.events, self.box.refused("acme", OLD)), ({}, []))

    def test_12_an_older_check_does_not_replace_a_newer_one(self):
        self.put("r1")
        self.deliver()
        test = self

        class Loses(Service):
            """It loses the event right after the first check has read it, and another check notices."""

            def fetch(self, tenant, stored):
                self.calls += 1
                found = test.new.events.get((tenant, stored))
                if self.calls == 1:
                    test.new.events.clear()
                    db = test.connect()
                    test.assertEqual(Outbox(db, clock=lambda: test.now).reconcile("acme", NEW, test.new).missing, ("r1",))
                    db.close()
                return found

        with self.assertRaises(RuntimeError):
            self.box.reconcile("acme", NEW, Loses())
        self.assertEqual(self.box._unsolved("acme", NEW), 1)

    def test_08_an_id_that_is_told_does_not_hide_another_that_was_sent(self):
        self.old.events["acme", "a"] = event("note h1")
        self.put("h1", stored={OLD: None})
        self.old.fail_after = True
        self.deliver()
        self.old.fail_after = False
        self.put("h1", stored={OLD: "a"})
        self.erase("h1")
        self.deliver()
        self.assertEqual((self.old.events, self.box.refused("acme", OLD)), ({}, []))

    def test_12_a_check_that_did_not_end_does_not_count(self):
        self.put("r1")
        self.deliver()
        self.new.fetch = None
        with self.assertRaises(TypeError):
            self.box.reconcile("acme", NEW, self.new)
        with self.assertRaises(NotReady) as caught:
            self.box.switch_reads("acme", NEW, reason="test", comparisons=0)
        self.assertIn("the last check of new did not end", str(caught.exception))

    def test_07_a_doubt_that_comes_while_an_event_is_taken_is_kept(self):
        self.put("h1")
        self.old.events["acme", "a"] = event("note h1")
        self.old.refuse = {"h1"}
        own, test = self.box._own, self

        def doubt():
            test.box._own = own
            db = test.connect()
            with db:
                Outbox(db).add_history("acme", "h1", event("note h1"), stored={OLD: None})
            db.close()
            return own()

        self.box._own = doubt
        self.box.deliver(OLD, self.old)
        self.erase("h1")
        self.deliver()
        self.assertEqual([row[:2] for row in self.box.refused("acme", OLD)], [("h1", "erase")])

    def test_10_hits_that_only_the_old_service_knows_lower_the_overlap(self):
        self.put("r1")
        self.deliver()
        served = Found((Hit("m0", SCOPE), Hit("x", SCOPE), Hit("y", SCOPE), Hit("z", SCOPE)))
        shadow = Shadow(self.connect, {OLD: self.old, NEW: self.new})
        shadow.compare("acme", OLD, NEW, SCOPE, "note", served, **now())
        self.assertTrue(shadow.close())
        row = self.db.execute("SELECT overlap, unknown, serving_unknown FROM memory_comparisons").fetchone()
        self.assertEqual(row, (0.25, 0, 3))

    def test_09_an_id_that_is_told_during_a_check_is_not_taken_as_checked(self):
        self.put("h1", stored={OLD: "a"})
        self.erase("h1")
        self.deliver()
        test = self

        class Told(Service):
            def fetch(self, tenant, stored):
                if not self.calls:
                    self.calls += 1
                    test.put("h1", stored={OLD: "b"})
                    test.deliver()
                return None

        self.assertEqual(self.box.reconcile("acme", OLD, Told()).checked, 0)

    def test_14_no_query_is_sent_once_a_service_is_disabled(self):
        asked = []
        self.new.recall = lambda *words: asked.append(words) or Found(())
        shadow, test = Shadow(self.connect, {OLD: self.old, NEW: self.new}), self
        keys = shadow._keys

        def disables(*words):
            if threading.current_thread() is shadow._threads[1]:
                db = test.connect()
                if NEW in Outbox(db).backends("acme"):
                    Outbox(db).disable("acme", NEW)
                db.close()
            return keys(*words)

        shadow._keys = disables
        shadow.compare("acme", OLD, NEW, SCOPE, "x", Found(()), **now())
        self.assertTrue(shadow.close())
        self.assertEqual((asked, shadow.broken), ([], 1))

    def test_14_a_worker_that_stood_still_sends_nothing_after_the_end(self):
        for disabled in (True, False):
            with self.subTest(disabled=disabled):
                self.put(f"r{disabled}")
                claim, self.new.calls = self.box._claim, 0

                def stands_still(*words):
                    self.box._claim = lambda *words: None
                    work = claim(*words)
                    self.now += 1000
                    if disabled:
                        self.box.disable("acme", NEW)
                    return work

                self.box._claim = stands_still
                self.box.deliver(NEW, self.new)
                del self.box._claim
                self.assertEqual(self.new.calls, 0)
                if disabled:
                    self.box.enable("acme", NEW, holds_history=False)
                self.now += 1000
                self.box.deliver(NEW, self.new)
                self.assertEqual(self.new.calls, 1)

    def test_11_a_wrong_hit_is_noted_whatever_else_is_unusable(self):
        self.new.answer = Found((Hit("x", "org:other"),), cost=float("nan"))
        shadow = Shadow(self.connect, {OLD: self.old, NEW: self.new})
        shadow.compare("acme", OLD, NEW, SCOPE, "x", Found(()), **now())
        self.assertTrue(shadow.close())
        self.assertEqual(self.db.execute("SELECT backend FROM memory_wrong_hits").fetchall(), [(NEW,)])

    def test_14_what_was_asked_before_a_service_was_enabled_is_not_sent_to_it(self):
        asked = []
        self.new.recall = lambda *words: asked.append(words) or Found(())
        before = now()
        self.box.disable("acme", NEW)
        Outbox(self.db).enable("acme", NEW, holds_history=False)
        for words in (before, now()):
            shadow = Shadow(self.connect, {OLD: self.old, NEW: self.new})
            shadow.compare("acme", OLD, NEW, SCOPE, "x", Found(()), **words)
            self.assertTrue(shadow.close())
        self.assertEqual((len(asked), len(self.comparisons())), (1, 1))

    def test_08_a_late_failure_after_the_erasure_asks_for_help(self):
        self.put("r1")
        test = self

        class Late(Service):
            """Another worker stores and erases the event. Then this one stores it again, and its answer is lost."""

            def store(self, tenant, key, item):
                test.deliver()
                db = test.connect()
                with db:
                    Outbox(db).erase("acme", "r1")
                db.close()
                test.now += 1000
                other = test.connect()
                Outbox(other, clock=lambda: test.now).deliver(NEW, test.new)
                other.close()
                test.new.events["acme", "again"] = dict(item)
                raise TimeoutError("the answer was lost")

        def deliver():
            db = test.connect()
            test.now += 1000
            Outbox(db, clock=lambda: test.now).deliver(NEW, test.new)
            db.close()

        self.deliver = deliver
        self.box.deliver(NEW, Late(), limit=1)
        self.now += 1000
        self.box.deliver(NEW, self.new)
        self.assertEqual([row[:2] for row in self.box.refused("acme", NEW)], [("r1", "erase")])

    def test_11_a_wrong_hit_counts_also_if_its_service_was_disabled_meanwhile(self):
        test = self

        def recall(*words):
            db = test.connect()
            Outbox(db).disable("acme", NEW)
            db.close()
            return Found((Hit("x", "org:other"),))

        self.new.recall = recall
        shadow = Shadow(self.connect, {OLD: self.old, NEW: self.new})
        shadow.compare("acme", OLD, NEW, SCOPE, "x", Found(()), **now())
        self.assertTrue(shadow.close())
        self.assertEqual(self.db.execute("SELECT backend FROM memory_wrong_hits").fetchall(), [(NEW,)])

    def test_07_a_doubt_that_comes_during_a_refused_request_is_kept(self):
        self.put("h1")
        test = self

        class Told(Service):
            def store(self, *words):
                db = test.connect()
                with db:
                    Outbox(db).add_history("acme", "h1", event("note h1"), stored={OLD: None})
                db.close()
                raise Refused("not valid")

        told = Told()
        self.box.deliver(OLD, told)
        self.erase("h1")
        self.box.deliver(OLD, told)
        self.assertEqual([row[:2] for row in self.box.refused("acme", OLD)], [("h1", "erase")])

    def test_08_each_copy_is_erased_although_one_is_refused(self):
        for stored in "abc":
            self.old.events["acme", stored] = event("note h1")
            self.put("h1", stored={OLD: stored})
        erase = self.old.erase

        def refuses(tenant, stored, scope):
            if stored in "ab":
                raise Refused("locked")
            erase(tenant, stored, scope)

        self.old.erase = refuses
        self.erase("h1")
        self.deliver()
        self.assertEqual(sorted(stored for _, stored in self.old.events), ["a", "b"])
        self.assertEqual(self.box.refused("acme", OLD), [("h1", "erase", "locked")])

    def test_11_hits_are_checked_once_the_database_can_be_read(self):
        for wrong in (NEW, OLD):
            with self.subTest(wrong=wrong):
                bad = Found((Hit("x", "org:other"),))
                shadow = Shadow(lambda: sqlite3.connect(self.path, timeout=0.01), {OLD: self.old, NEW: self.new})

                def recall(*words):
                    self.locks.execute("BEGIN EXCLUSIVE")
                    self.locked.set()
                    return bad

                self.locks, self.locked = sqlite3.connect(self.path, check_same_thread=False, isolation_level=None), threading.Event()
                self.addCleanup(self.locks.close)
                self.new.recall = recall
                if wrong == OLD:
                    recall()
                shadow.compare("acme", OLD, NEW, SCOPE, "x", bad if wrong == OLD else Found(()), **now())
                self.assertTrue(self.locked.wait(10))
                deadline = time.monotonic() + 10
                while shadow.broken < 2 and time.monotonic() < deadline:
                    time.sleep(0.01)
                self.new.recall = lambda *words: Found(())
                self.locks.execute("COMMIT")
                self.assertTrue(shadow.close())
                found = self.db.execute("SELECT COUNT(*) FROM memory_wrong_hits WHERE backend = ?", (wrong,)).fetchone()[0]
                self.assertEqual((found, shadow.unchecked), (1, 0))

    def test_08_what_a_service_said_about_an_event_leaves_too(self):
        def refuses(tenant, key, item):
            raise Refused(f"not valid: {item['text']}")

        self.put("r1")
        self.new.fail_after = True
        self.deliver()
        self.erase("r1")
        # It is sent again to learn its ID, and refused only now.
        self.new.store = refuses
        self.deliver()
        self.box.skip("acme", NEW, "r1", reason="erased by hand")
        self.assertIsNone(self.content("r1"))
        self.assertNotIn("note r1", "".join(self.db.iterdump()))

    def test_01_settings_that_cannot_work_are_refused(self):
        for lease in (0, -1, float("nan"), float("inf")):
            with self.assertRaises(ValueError):
                Outbox(self.db, lease_seconds=lease)
        for waiting in (0, -1):
            with self.assertRaises(ValueError):
                Shadow(self.connect, {}, waiting=waiting)

    def test_08_a_late_refusal_after_the_erasure_asks_for_help_if_it_may_be_stored(self):
        for may_be_stored in (True, False):
            with self.subTest(may_be_stored=may_be_stored):
                key, test = f"r{may_be_stored}", self
                self.put(key)

                class Late(Service):
                    def store(self, *words):
                        db = test.connect()
                        other = Outbox(db, clock=lambda: test.now)
                        test.now += 1000
                        other.deliver(NEW, test.new)
                        with db:
                            other.erase("acme", key)
                        other.deliver(NEW, test.new)
                        db.close()
                        raise Refused("taken", may_be_stored=may_be_stored)

                self.box.deliver(NEW, Late(), limit=1)
                self.now += 1000
                self.box.deliver(NEW, self.new)
                asks = [row[:2] for row in self.box.refused("acme", NEW) if row[0] == key]
                self.assertEqual(asks, [(key, "erase")] if may_be_stored else [])

    def test_07_an_erased_event_is_not_sent_again_once_its_id_is_known(self):
        self.old.events["acme", "a"] = event("note h1")
        self.put("h1", stored={OLD: None})
        self.erase("h1")
        self.put("h1", stored={OLD: "a"})
        self.deliver()
        self.assertEqual((self.old.calls, self.old.events, self.box.refused("acme", OLD)), (0, {}, []))
        self.assertIsNone(self.content("h1"))

    def still(self):
        """For a clock that stands still from here on."""
        self.box._clock = lambda: 5000.0
        with self.db:
            self.db.execute("UPDATE memory_deliveries SET next_at = 0")

    def not_ready(self, to=NEW):
        with self.assertRaises(NotReady) as refused:
            self.box.switch_reads("acme", to, reason="move", comparisons=0)
        return refused.exception.reasons

    def test_12_an_event_that_the_check_left_out_counts_whatever_the_clock_says(self):
        self.still()
        self.box.close_history("acme", gaps=[])
        self.put("r1")
        self.assertEqual(self.box.reconcile("acme", NEW, self.new).checked, 0)
        self.box.deliver(NEW, self.new)
        self.assertEqual(self.not_ready(), ["the last check of new left out 1 events"])
        self.assertEqual(self.box.reconcile("acme", NEW, self.new).checked, 1)
        self.box.switch_reads("acme", NEW, reason="move", comparisons=0)

    def test_12_an_erasure_that_the_check_left_out_counts_whatever_the_clock_says(self):
        self.still()
        self.box.close_history("acme", gaps=[])
        self.put("r1")
        self.box.deliver(NEW, self.new)
        self.box.reconcile("acme", NEW, self.new)
        self.erase("r1")
        self.assertEqual(self.box.reconcile("acme", NEW, self.new).checked, 0)
        self.box.deliver(NEW, self.new)
        self.assertEqual(self.not_ready(), ["the last check of new left out 1 events"])
        self.assertEqual(self.box.reconcile("acme", NEW, self.new).checked, 1)
        self.box.switch_reads("acme", NEW, reason="move", comparisons=0)

    def test_13_a_check_from_before_the_switch_does_not_count_whatever_the_clock_says(self):
        self.still()
        self.box.close_history("acme", gaps=[])
        for name, service in ((OLD, self.old), (NEW, self.new)):
            self.box.reconcile("acme", name, service)
        self.box.switch_reads("acme", NEW, reason="move", comparisons=0)
        self.assertEqual(self.not_ready(OLD), ["old was not reconciled lately"])
        self.box.reconcile("acme", OLD, self.old)
        self.box.switch_reads("acme", OLD, reason="back", comparisons=0)

    def test_12_what_comes_after_the_check_does_not_have_to_be_in_it(self):
        self.box.close_history("acme", gaps=[])
        self.put("r1")
        self.deliver()
        self.box.reconcile("acme", NEW, self.new)
        self.put("r2")
        self.put("r3")
        self.deliver()
        self.erase("r3")
        self.deliver()
        self.box.switch_reads("acme", NEW, reason="move", comparisons=0)

    def test_12_a_check_from_the_future_does_not_count(self):
        self.box.close_history("acme", gaps=[])
        self.box.reconcile("acme", NEW, self.new)
        self.now -= 500
        self.assertEqual(self.not_ready(), ["new was not reconciled lately"])

    def test_08_a_late_success_does_not_hide_a_late_failure(self):
        """Three workers send one event, and two of them return only after it was erased."""
        self.put("r1")
        there = {}

        class Shared(Service):
            def __init__(self, stored, before=lambda: None, fails=False):
                super().__init__()
                self.stored, self.before, self.fails = stored, before, fails

            def store(self, tenant, key, item):
                there[self.stored] = item
                self.before()
                if self.stored == "id2":
                    there["id2"] = item
                if self.fails:
                    raise TimeoutError("the answer was lost")
                return "id1"

            def erase(self, tenant, stored, scope):
                there.pop(stored, None)

        def other(service, erases=False):
            self.now += 1000
            db = self.connect()
            box = Outbox(db, clock=lambda: self.now)
            box.deliver(NEW, service, limit=1)
            if erases:
                with db:
                    box.erase("acme", "r1")
                self.now += 1000
                box.deliver(NEW, service)
            db.close()

        # The failure is noted while the first worker, whose answer comes last, still waits for it.
        last = Shared("id2", lambda: other(Shared("id1"), erases=True), fails=True)
        self.box.deliver(NEW, Shared("id1", lambda: other(last)), limit=1)
        self.now += 1000
        self.box.deliver(NEW, Shared("id1"))
        self.assertIn("id2", there)
        self.assertEqual([row[:2] for row in self.box.refused("acme", NEW)], [("r1", "erase")])

    def test_14_an_id_that_arrives_after_the_end_is_kept(self):
        self.put("r1")
        test = self

        class Ends(Service):
            def store(self, *words):
                stored = super().store(*words)
                db = test.connect()
                Outbox(db).disable("acme", NEW)
                db.close()
                return stored

        ends = Ends()
        self.box.deliver(NEW, ends)
        self.assertEqual(len(ends.events), 1)
        self.erase("r1")
        self.box.enable("acme", NEW, holds_history=False)
        self.now += 1000
        self.box.deliver(NEW, ends)
        self.assertEqual((ends.events, self.box.refused("acme", NEW)), ({}, []))

    def test_08_anvaydb_reports_what_it_did_not_find(self):
        class Erased:
            not_found = ("m1",)

        class Hidden:
            """The event is in a scope that this token may not see."""

            def erase(self, scope, ids):
                return Erased()

            def wait_until_erased(self, erased, timeout):
                pass

            def event(self, stored):
                raise NotFound(404, "NOT_FOUND", "no such event", {})

        self.put("r1")
        self.deliver()
        self.erase("r1")
        self.box.deliver(NEW, AnvayBackend({"acme": Hidden()}))
        self.assertEqual([row[:2] for row in self.box.refused("acme", NEW)], [("r1", "erase")])

    def test_11_a_wrong_hit_is_noted_once_the_database_is_free(self):
        for wrong in (NEW, OLD):
            with self.subTest(wrong=wrong):
                bad = Found((Hit("x", "org:other"),))
                self.new.answer = bad if wrong == NEW else Found(())
                shadow = Shadow(lambda: sqlite3.connect(self.path, timeout=0.01), {OLD: self.old, NEW: self.new})
                self.db.execute("BEGIN IMMEDIATE")
                shadow.compare("acme", OLD, NEW, SCOPE, "x", bad if wrong == OLD else Found(()), **now())
                deadline = time.monotonic() + 10
                while shadow.broken < 2 and time.monotonic() < deadline:
                    time.sleep(0.01)
                self.db.execute("COMMIT")
                self.assertTrue(shadow.close())
                found = self.db.execute("SELECT COUNT(*) FROM memory_wrong_hits WHERE backend = ?", (wrong,)).fetchone()[0]
                self.assertEqual((found, shadow.unchecked), (1, 0))
                self.assertEqual(self.box.route("acme"), None if wrong == OLD else OLD)

    def test_07_history_of_an_event_that_was_erased_before(self):
        self.old.events["acme", "a"] = event("note h1")
        self.erase("h1")
        self.deliver()
        self.assertEqual(len(self.box.refused("acme", OLD)), 1)
        self.assertFalse(self.put("h1", stored={OLD: "a"}))
        self.deliver()
        self.assertEqual((self.old.events, self.box.refused("acme", OLD)), ({}, []))
        self.assertIsNone(self.content("h1"))
        # A check looks for it too.
        self.old.events["acme", "a"] = event("note h1")
        self.assertEqual(self.box.reconcile("acme", OLD, self.old).left_over, ("h1",))

    def test_07_an_id_that_is_told_during_an_erasure_counts(self):
        self.put("h1", stored={OLD: "a"})
        self.put("h1", stored={OLD: "b"})
        self.erase("h1")
        test = self

        class Told(Service):
            def erase(self, tenant, stored, scope):
                # When the last one that was known is under way.
                if stored == "b" and not self.calls:
                    self.calls += 1
                    db = test.connect()
                    with db:
                        Outbox(db).add_history("acme", "h1", event("note h1"), stored={OLD: "c"})
                    db.close()
                super().erase(tenant, stored, scope)

        told = Told()
        told.events = {("acme", stored): event("note h1") for stored in "abc"}
        self.box.deliver(OLD, told, limit=1)
        self.now += 1000
        self.box.deliver(OLD, told)
        self.assertEqual(told.events, {})

    def test_01_a_comma_in_a_time_is_as_good_as_a_point(self):
        with self.assertRaises(ValueError), self.db:
            self.box.enqueue("acme", "r1", event("x") | {"observed_at": "2026-12-23T06:00:00,1234569Z"})
        with self.db:
            self.box.enqueue("acme", "r1", event("x") | {"observed_at": "2026-12-23T06:00:00,5Z"})
            self.assertFalse(self.box.enqueue("acme", "r1", event("x") | {"observed_at": "2026-12-23T06:00:00.5Z"}))

    def test_01_labels_are_a_list(self):
        with self.assertRaises(ValueError):
            self.box.enqueue("acme", "r1", event("x", labels="review"))

    def test_09_an_erasure_during_a_check_sends_nothing_again(self):
        self.put("r1")
        self.deliver()
        test = self

        class Erases(Service):
            def fetch(self, *words):
                db = test.connect()
                with db:
                    Outbox(db).erase("acme", "r1")
                db.close()
                return None

        self.box.reconcile("acme", NEW, Erases(), repair=True)
        self.assertEqual(self.box.status("acme", NEW).waiting, 1)
        self.deliver()
        self.assertEqual(self.new.calls, 1)

    def test_12_an_event_from_before_the_check_has_to_be_in_it(self):
        self.box.close_history("acme", gaps=[])
        self.put("r1")
        self.now += 1
        self.box.reconcile("acme", NEW, self.new)
        self.deliver()
        with self.assertRaises(NotReady) as refused:
            self.box.switch_reads("acme", NEW, reason="move", comparisons=0, check_age_seconds=9999)
        self.assertEqual(refused.exception.reasons, ["the last check of new left out 1 events"])

    def test_09_each_known_copy_is_checked(self):
        self.put("r1")
        self.deliver()
        self.erase("r1")
        self.deliver()
        with self.db:
            self.db.execute("INSERT INTO memory_copies SELECT number, 'new', 'copy' FROM memory_items WHERE kind = 'event'")
        self.new.events["acme", "copy"] = event("note r1")
        plain, self.new.erase = self.new.erase, lambda *words: None
        self.assertEqual(self.box.reconcile("acme", NEW, self.new, repair=True).left_over, ("r1",))
        self.deliver()
        # The service says that it did it.
        self.assertEqual(self.box.reconcile("acme", NEW, self.new, repair=True).left_over, ("r1",))
        self.new.erase = plain
        self.deliver()
        self.assertTrue(self.box.reconcile("acme", NEW, self.new).clean)
        self.assertEqual(self.new.events, {})

    def test_14_a_check_from_before_a_return_does_not_count(self):
        self.put("r1")
        self.deliver()
        test = self

        class Returns(Service):
            def fetch(self, *words):
                found = test.new.events["acme", "m0"]
                db = test.connect()
                Outbox(db).disable("acme", NEW)
                Outbox(db).enable("acme", NEW, holds_history=False)
                db.close()
                return found

            def recall(self, *words):
                self.fetch()
                return Found(())

        with self.assertRaises(LookupError):
            self.box.reconcile("acme", NEW, Returns())
        self.assertIsNone(self.db.execute("SELECT 1 FROM memory_checks").fetchone())
        returns = Returns()
        shadow = Shadow(self.connect, {OLD: self.old, NEW: returns})
        shadow.compare("acme", OLD, NEW, SCOPE, "x", Found(()), **now())
        shadow.close()
        self.assertEqual(self.comparisons(), [])

    def test_12_an_erasure_from_before_the_check_has_to_be_in_it(self):
        self.box.close_history("acme", gaps=[])
        self.put("r1")
        self.deliver()
        self.erase("r1")
        self.now += 1
        self.box.reconcile("acme", NEW, self.new)
        # The service says that it did it.
        self.new.erase = lambda *words: None
        self.now += 1
        self.box.deliver(NEW, self.new)
        with self.assertRaises(NotReady) as refused:
            self.box.switch_reads("acme", NEW, reason="move", comparisons=0)
        self.assertEqual(refused.exception.reasons, ["the last check of new left out 1 events"])
        self.assertEqual(self.box.reconcile("acme", NEW, self.new).left_over, ("r1",))

    def test_14_an_accepted_gap_stays_whatever_its_reason(self):
        self.new.refuse = {"r1"}
        self.put("r1")
        self.deliver()
        self.box.skip("acme", NEW, "r1", reason="disabled")
        self.box.disable("acme", NEW)
        self.box.enable("acme", NEW, holds_history=False)
        self.assertEqual(self.box.status("acme", NEW).waiting, 0)

    def test_09_a_repair_does_not_undo_an_erasure(self):
        self.put("r1")
        self.deliver()
        self.new.events.clear()
        db = self.connect()
        self.addCleanup(db.close)
        test = self

        class Erases(Service):
            def fetch(self, *words):
                with db:
                    Outbox(db).erase("acme", "r1")
                test.deliver_only_new()
                return None

        self.box.reconcile("acme", NEW, Erases(), repair=True)
        self.deliver()
        status = self.box.status("acme", NEW)
        self.assertEqual((status.waiting, self.new.events, self.new.calls), (0, {}, 1))
        # Something left over is erased again.
        self.new.events["acme", "m0"] = event("note r1")
        self.assertEqual(self.box.reconcile("acme", NEW, self.new, repair=True).left_over, ("r1",))
        self.deliver()
        self.assertTrue(self.box.reconcile("acme", NEW, self.new).clean)

    def deliver_only_new(self):
        db = self.connect()
        self.now += 1000
        Outbox(db, clock=lambda: self.now).deliver(NEW, self.new)
        db.close()

    def test_02_a_name_that_is_not_enabled_is_an_error(self):
        for call in (
            lambda: self.box.status("acme", "typo"), lambda: self.box.reconcile("acme", "typo", self.new),
        ):
            with self.assertRaises(LookupError):
                call()
        for empty in ({"data": None}, {"text": None}):
            with self.assertRaises(ValueError):
                self.box.enqueue("acme", "r1", {"scope": SCOPE, "observed_at": "2026-12-23T06:00:00Z", **empty})
        self.box.enable("acme", NEW, holds_history=False)
        with self.assertRaises(ValueError):
            self.box.enable("acme", NEW, holds_history=True)

    def test_03_a_tenant_whose_requests_fail_does_not_hold_up_others(self):
        class Rejects(Service):
            def store(self, tenant, *words):
                if tenant == "acme":
                    raise PermissionError
                return super().store(tenant, *words)

        self.new = Rejects()
        self.enable("globex")
        for number in range(20):
            self.put(f"r{number}")
        self.put("g1", "globex")
        self.assertEqual(self.deliver()[1], 1)

    def test_11_what_was_served_is_checked_whatever_the_other_does(self):
        self.enable("globex")
        self.put("mine")
        self.put("secret", "globex")
        self.put("gone")
        self.deliver()
        self.erase("gone")
        before = time.time()
        self.box._clock = time.time
        self.box.deliver(OLD, self.old)
        ids = {key: stored for (_, key), stored in self.old.ids.items()}
        go_on = threading.Event()

        class Hangs(Service):
            def recall(self, *words):
                go_on.wait(10)
                return Found(())

        def serve(stored, asked_at, expected, global_ids=True):
            self.old.global_ids, self.new = global_ids, Hangs()
            shadow = self.shadow(waiting=1)
            for _ in range(3):
                shadow.compare("acme", OLD, NEW, SCOPE, "x", Found((Hit(ids["mine"], SCOPE),)), **now())
            shadow.compare("acme", OLD, NEW, SCOPE, "x", Found((Hit(stored, SCOPE),)), limit=5, asked_at=asked_at, took_ms=1)
            deadline = time.monotonic() + 2
            while self.box.route("acme") != expected and time.monotonic() < deadline:
                time.sleep(0.01)
            time.sleep(0.1)
            self.assertEqual(self.box.route("acme"), expected)
            go_on.set()
            self.assertTrue(shadow.close())
            go_on.clear()
            with self.db:
                self.db.execute("DELETE FROM memory_reads WHERE backend IS NULL")

        # It was erased after the answer, or the ID means something else for this tenant.
        serve(ids["gone"], before - 1, OLD)
        serve(ids["secret"], time.time(), OLD, global_ids=False)
        serve(ids["gone"], time.time(), None)
        serve(ids["secret"], time.time(), None)

    def test_11_a_wrong_hit_that_comes_after_the_switch_stops_reads(self):
        self.put("r1")
        self.deliver()
        entered, go_on = threading.Event(), threading.Event()

        class Late(Service):
            def recall(self, *words):
                entered.set()
                go_on.wait(10)
                return Found((Hit("x", "org:acme/dept:legal"),))

        self.new = Late()
        shadow = self.shadow()
        shadow.compare("acme", OLD, NEW, SCOPE, "x", Found(()), **now())
        entered.wait(10)
        with self.db:
            self.box._read_from("acme", NEW, "move")
        go_on.set()
        self.assertTrue(shadow.close())
        self.assertIsNone(self.box.route("acme"))

    def test_11_an_erased_hit_stays_wrong_while_it_is_erased_again(self):
        self.put("r1")
        self.deliver()
        self.erase("r1")
        self.deliver()
        stored = self.old.ids["acme", "r1"]
        self.old.events["acme", stored] = event("note r1")
        self.box.reconcile("acme", OLD, self.old, repair=True)
        self.assertEqual(self.box.status("acme", OLD).waiting, 1)
        served = now()
        # The repair ends before the check of what was served.
        self.box._clock = time.time
        self.box.deliver(OLD, self.old)
        self.assertEqual(self.old.events, {})
        shadow = self.shadow()
        shadow.compare("acme", OLD, NEW, SCOPE, "note", Found((Hit(stored, SCOPE),)), **served)
        shadow.close()
        self.assertIsNone(self.box.route("acme"))

    def test_12_comparisons_from_before_a_change_do_not_count(self):
        shadow = self.shadow()
        for asked_at in (self.now - 1, self.now + 1):
            shadow.compare("acme", OLD, NEW, SCOPE, "x", Found(()), limit=5, asked_at=asked_at, took_ms=1)
        # The reads do not come from there.
        shadow.compare("acme", NEW, OLD, SCOPE, "x", Found(()), **now())
        shadow.close()
        self.assertEqual(len(self.comparisons()), 1)
        self.box.disable("acme", NEW)
        self.assertEqual(self.comparisons(), [])

    def test_11_a_late_finding_does_not_stop_another_backend(self):
        with self.db:
            self.box._found_wrong("acme", NEW, 1)
        self.assertEqual(self.box.route("acme"), OLD)
        with self.db:
            self.box._found_wrong("acme", OLD, 1)
        self.assertIsNone(self.box.route("acme"))
        # Stopping the reads does not solve it.
        self.box.reconcile("acme", OLD, self.old)
        with self.assertRaises(NotReady) as refused:
            self.box.switch_reads("acme", OLD, reason="again", comparisons=0)
        self.assertEqual(refused.exception.reasons, ["old returned 1 hits that acme may not see"])
        self.assertEqual(self.box.resolve_wrong_hits("acme", OLD, reason="the grant was wrong"), 1)
        self.assertIsNone(self.box.route("acme"))
        self.box.switch_reads("acme", OLD, reason="again", comparisons=0)

    def test_10_too_many_answers_are_counted(self):
        go_on = threading.Event()

        def connect():
            go_on.wait(10)
            return self.connect()

        shadow = Shadow(connect, {OLD: self.old, NEW: self.new}, waiting=1)
        for _ in range(110):
            shadow.compare("acme", OLD, NEW, SCOPE, "x", Found(()), **now())
        self.assertGreaterEqual(shadow.unchecked, 9)
        go_on.set()
        self.assertTrue(shadow.close())

    def test_04_new_events_do_not_keep_a_retry_waiting(self):
        self.new.fail_after = True
        self.put("r1")
        self.box.deliver(NEW, self.new)
        self.new.fail_after = False
        self.now += 1000
        for number in range(3):
            self.put(f"new{number}")
        self.box.deliver(NEW, self.new, limit=1)
        self.assertEqual(self.box.status("acme", NEW).watermark, 1)

    def test_06_a_gap_that_was_accepted_is_no_problem_any_more(self):
        for key in ("r1", "r2"):
            self.put(key)
        self.deliver()
        self.new.events.clear()
        self.new.refuse = {"r1", "r2"}
        self.assertEqual(self.box.reconcile("acme", NEW, self.new, repair=True).unsolved, 2)
        self.deliver()
        self.box.skip("acme", NEW, "r1", reason="it is not needed")
        self.erase("r2")
        self.deliver()
        self.assertTrue(self.box.reconcile("acme", NEW, self.new).clean)

    def test_11_the_scope_that_was_stored_counts(self):
        with self.db:
            self.box.enqueue("acme", "r1", event("note") | {"scope": "org:acme/dept:legal"})
        self.deliver()
        self.new.answer = Found((Hit(self.new.ids["acme", "r1"], SCOPE),))
        shadow = self.shadow()
        shadow.compare("acme", OLD, NEW, SCOPE, "note", Found(()), **now())
        shadow.close()
        self.assertEqual(self.comparisons()[-1][2], 1)

    def test_09_a_check_sends_nothing_to_a_backend_that_was_disabled(self):
        self.put("r1")
        self.deliver()
        test = self

        class Disables(Service):
            def fetch(self, *words):
                self.calls += 1
                db = test.connect()
                Outbox(db).disable("acme", NEW)
                db.close()
                return None

        self.put("r2")
        self.deliver()
        disables = Disables()
        with self.assertRaises(LookupError):
            self.box.reconcile("acme", NEW, disables, repair=True)
        self.assertEqual(disables.calls, 1)
        self.assertEqual(self.deliver(), (0, 0))

    def test_09_a_check_tells_true_from_one(self):
        item = {"scope": SCOPE, "observed_at": "2026-12-23T06:00:00Z", "data": {"enabled": True}}
        with self.db:
            self.box.enqueue("acme", "r1", item)
        self.deliver()
        self.assertTrue(self.box.reconcile("acme", NEW, self.new).clean)
        self.new.events["acme", "m0"]["data"] = {"enabled": 1}
        self.assertEqual(self.box.reconcile("acme", NEW, self.new).different, ("r1",))

    def test_05_a_commit_that_fails_leaves_the_connection_usable(self):
        self.put("r1")
        reader = self.connect()
        self.addCleanup(reader.close)
        reader.execute("BEGIN")
        reader.execute("SELECT COUNT(*) FROM memory_items").fetchone()
        db = sqlite3.connect(self.path, timeout=0.05)
        self.addCleanup(db.close)
        box = Outbox(db, clock=lambda: self.now)
        with self.assertRaises(sqlite3.OperationalError):
            box.deliver(NEW, self.new)
        reader.rollback()
        self.assertEqual(box.deliver(NEW, self.new), 1)

    def test_10_a_connection_that_fails_does_not_block(self):
        def fails():
            raise sqlite3.OperationalError

        shadow = Shadow(fails, {OLD: self.old, NEW: self.new}, waiting=1)
        for _ in range(5):
            shadow.compare("acme", OLD, NEW, SCOPE, "x", Found(()), **now())
        self.assertTrue(shadow.close(10))
        self.assertEqual(shadow.broken, 5)
        self.assertEqual(shadow.unchecked, 5)

    def test_13_a_check_from_before_the_switch_does_not_count(self):
        self.box.close_history("acme", gaps=[])
        self.put("r1")
        self.deliver()
        for name, service in ((OLD, self.old), (NEW, self.new)):
            self.box.reconcile("acme", name, service)
        self.now += 1
        self.box.switch_reads("acme", NEW, reason="move", comparisons=0)
        with self.assertRaises(NotReady) as refused:
            self.box.switch_reads("acme", OLD, reason="back", comparisons=0)
        self.assertEqual(refused.exception.reasons, ["old was not reconciled lately"])

    def test_14_a_check_from_before_does_not_count_after_a_return(self):
        self.box.close_history("acme", gaps=[])
        self.put("r1")
        self.deliver()
        self.box.reconcile("acme", NEW, self.new)
        self.box.disable("acme", NEW)
        self.new.events.clear()
        self.box.enable("acme", NEW, holds_history=False)
        with self.assertRaises(NotReady) as refused:
            self.box.switch_reads("acme", NEW, reason="move", comparisons=0)
        self.assertEqual(refused.exception.reasons, ["new was not reconciled lately"])

    def test_09_a_request_that_fails_once_does_not_end_a_check(self):
        self.put("r1")
        self.deliver()

        class Flaky(Service):
            def fetch(self, *words):
                self.calls += 1
                if self.calls < 3:
                    raise ConnectionError
                return super().fetch(*words)

        flaky = Flaky()
        flaky.events = self.new.events
        self.assertTrue(self.box.reconcile("acme", NEW, flaky).clean)

    def test_08_erased_content_is_not_left_in_the_file(self):
        with self.db:
            self.box.enqueue("acme", "r1", event("quagga" * 5000))
        self.deliver()
        self.erase("r1")
        self.deliver()
        self.assertNotIn(b"quaggaquagga", self.path.read_bytes())


if __name__ == "__main__":
    unittest.main()

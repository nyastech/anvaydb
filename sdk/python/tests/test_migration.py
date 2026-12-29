"""The migration tools against stand-ins for both services. ``move_to_anvaydb.py`` uses a real server."""

import sqlite3
import tempfile
import threading
import time
import unittest
from pathlib import Path

from anvaydb.migration import Found, Hit, NotReady, Outbox, Refused, Shadow

OLD, NEW = "old", "new"
SCOPE = "org:acme/dept:sales/agent:prospector"


def event(text, **more):
    return {"scope": SCOPE, "text": text, "observed_at": "2026-12-23T06:00:00Z", **more}


class Service:
    """A memory service in this process, which can fail in each way that matters."""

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

    def put(self, key, tenant="acme", **more):
        with self.db:
            return self.box.enqueue(tenant, key, event(f"note {key}"), **more)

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
        with self.assertRaises(ValueError), self.db:
            self.box.enqueue("globex", "g1", event("secret"))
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
        self.assertEqual(self.new.calls, 5)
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
        self.assertEqual(self.deliver(), (0, 1))
        self.assertEqual(self.box.reconcile("acme", NEW, self.new).missing, ())
        # The same moment and labels, written differently.
        self.new.events["acme", ids["c"]] |= {"observed_at": "2026-12-23T07:00:00.0+01:00", "labels": []}
        self.assertNotIn("c", self.box.reconcile("acme", NEW, self.new).different)

    def shadow(self, **options):
        return Shadow(self.connect, {OLD: self.old, NEW: self.new}, **options)

    def comparisons(self):
        return self.db.execute(
            "SELECT failed, overlap, unauthorized, unknown FROM memory_comparisons ORDER BY id").fetchall()

    def test_10_a_comparison_never_disturbs_the_application(self):
        self.put("r1")
        self.put("r2")
        self.deliver()
        shadow = self.shadow()
        served = self.old.recall("acme", SCOPE, "note", 5)
        shadow.compare("acme", OLD, NEW, SCOPE, "note", served, 3.0)
        ids = {key: stored for (_, key), stored in self.new.ids.items()}
        self.new.answer = Found((Hit(ids["r1"], SCOPE), Hit("strange", SCOPE)), cost=0.5)
        shadow.close()
        self.assertEqual(self.comparisons()[0][0], 0)
        shadow = self.shadow()
        shadow.compare("acme", OLD, NEW, SCOPE, "note", served, 3.0)
        self.assertIsNone(shadow.close())
        self.assertEqual(self.comparisons()[-1], (0, 0.5, 0, 1))
        self.new.fail_before = True
        shadow = self.shadow()
        shadow.compare("acme", OLD, NEW, SCOPE, "note", served, 3.0)
        shadow.close()
        self.assertEqual(self.comparisons()[-1], (1, None, 0, 0))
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
        shadow.compare("acme", OLD, NEW, SCOPE, "note", served, 3.0)
        entered.wait(10)
        shadow.compare("acme", OLD, NEW, SCOPE, "note", served, 3.0)
        shadow.compare("acme", OLD, NEW, SCOPE, "note", served, 3.0)
        self.assertLess(time.monotonic() - began, 5)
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
            shadow.compare("acme", OLD, NEW, SCOPE, "note", served, 1.0)
            shadow.close()
            self.assertEqual(self.comparisons()[-1][2], 1)
        self.assertEqual(self.box.route("acme"), OLD)
        with self.assertRaises(NotReady) as refused:
            self.box.switch_reads("acme", NEW, reason="move", comparisons=1)
        self.assertEqual(refused.exception.reasons, ["new returned 3 hits that acme may not see"])

        self.new.answer = None
        # A scope that the caller named is fine.
        shadow = self.shadow()
        shadow.compare("acme", OLD, NEW, SCOPE, "x", Found((Hit("y", "org:acme"),)), 1.0, also_allowed=["org:acme"])
        shadow.close()
        self.assertEqual(self.box.route("acme"), OLD)
        shadow = self.shadow()
        shadow.compare("acme", OLD, NEW, SCOPE, "x", Found((Hit("y", "org:acme"),)), 1.0)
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
        self.assertEqual(reasons(), ["new lacks 2 waiting and 0 refused items", "the last check of new found 2 problems"])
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
        with self.assertRaises(NotReady):
            self.box.switch_reads("acme", OLD, reason="back", comparisons=0)
        self.old.fail_before = False
        self.deliver()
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


if __name__ == "__main__":
    unittest.main()

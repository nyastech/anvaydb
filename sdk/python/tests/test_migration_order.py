"""Random orders of everything that can happen during a move, also in the middle of a request. In the
end, each service has to hold exactly what the application has. ``ANVAY_FIRST`` and
``ANVAY_ORDERS`` choose which."""

import json
import os
import random
import sqlite3
import unittest

from anvaydb.migration import Found, Hit, Outbox, Refused, Shadow

NAMES = ("old", "new")
SCOPE = "org:acme/ws:one"
LEASE = 120


class Died(BaseException):
    """The worker's process ended."""


class Service:
    """It finds an event by its key as long as it has it, and forgets the key with it."""

    def __init__(self, world, name):
        self.world, self.name, self.events, self.next = world, name, {}, 0

    def store(self, tenant, key, item):
        began = self.world.now
        self.world.fault(self.name)
        if self.world.rng.random() < self.world.refuses:
            raise Refused("no")
        stored = next((stored for stored, (owner, _) in self.events.items() if owner == key), None)
        if stored is None:
            self.next += 1
            stored = f"{self.name}{self.next}"
            self.events[stored] = (key, dict(item))
        # The one case that is left out (decision 0021): a worker outlives its lease, stores the event
        # again after its erasure, and never tells the ID.
        self.world.fault(self.name, since=began)
        return stored

    def erase(self, tenant, stored, scope):
        self.world.fault(self.name)
        self.events.pop(stored, None)
        self.world.fault(self.name)

    def fetch(self, tenant, stored):
        self.world.fault(self.name, fails=False)
        if not self.world.calm and self.world.rng.random() < 0.05:
            return None  # It is not visible for a moment.
        return self.events.get(stored, (None, None))[1]


class World:
    def __init__(self, seed):
        self.rng, self.now, self.depth, self.calm = random.Random(seed), 1000.0, 0, False
        self.refuses = self.rng.choice((0.0, 0.1))
        # Several connections would only wait for each other here. All transactions are short.
        self.db = sqlite3.connect(":memory:")
        self.box = Outbox(self.db, clock=lambda: self.now, lease_seconds=LEASE)
        self.box.create_tables()
        self.services = {name: Service(self, name) for name in NAMES}
        for name in NAMES:
            self.enable(name)
        keys = [f"k{number}" for number in range(6) if self.rng.random() < 0.3]
        self.before = {key: {"scope": SCOPE, "text": key, "observed_at": "2026-12-23T06:00:00Z"} for key in keys}
        self.services["old"].events = {f"before-{key}": (key, item) for key, item in self.before.items()}
        self.kept, self.erased, self.given_up = {}, set(), set()

    def fault(self, name, fails=True, since=None):
        """Anything else can happen here, before or after the request was carried out."""
        if self.calm:
            return
        if self.depth < 3 and self.rng.random() < 0.35:
            self.depth += 1
            for _ in range(self.rng.randint(1, 5)):
                self.step()
            self.depth -= 1
        chance = self.rng.random()
        fails = fails and (since is None or self.now - since <= LEASE)
        if fails and chance < 0.1:
            raise ConnectionError
        if fails and chance < 0.15:
            raise Died

    def deliver(self, name):
        try:
            self.box.deliver(name, self.services[name], limit=self.rng.randint(1, 3))
        except Died:
            pass

    def enabled(self):
        return list(self.box.backends("acme"))

    def enable(self, name):
        self.box.enable("acme", name, holds_history=name == "old")

    def history(self, key):
        """The old service has something from before, whose ID may not be known."""
        if "old" not in self.enabled() or key not in self.before:
            return
        with self.db:
            stored = self.rng.choice((f"before-{key}", None))
            self.box.add_history("acme", key, self.before[key], stored={"old": stored})
        if key not in self.erased:
            self.kept[key] = key

    def step(self):
        choice = self.rng.random()
        key = f"k{self.rng.randint(0, 5)}"
        name = self.rng.choice(NAMES)
        if choice < 0.2 and self.enabled():
            with self.db:
                self.box.enqueue("acme", key, {"scope": SCOPE, "text": key, "observed_at": "2026-12-23T06:00:00Z"})
            if key not in self.erased:
                self.kept[key] = key
        elif choice < 0.3 and self.enabled():
            with self.db:
                self.box.erase("acme", key)
            self.kept.pop(key, None)
            self.erased.add(key)
        elif choice < 0.65:
            self.deliver(name)
        elif choice < 0.8:
            self.now += self.rng.choice((1, 200, 1000))
        elif choice < 0.88:
            self.reconcile(name)
        elif choice < 0.92:
            self.box.retry("acme", name)
        elif choice < 0.94:
            self.give_up(name)
        elif choice < 0.97:
            try:
                self.box.disable("acme", name)
            except ValueError:
                pass
        elif choice < 0.985:
            self.enable(name)
        else:
            self.history(key)

    def reconcile(self, name):
        try:
            return self.box.reconcile("acme", name, self.services[name], repair=True)
        except (LookupError, RuntimeError):
            # It was disabled, or another check has begun meanwhile.
            return None

    def give_up(self, name):
        """Somebody accepts each gap, and erases by hand what the outbox cannot."""
        for key, kind, _ in self.box.refused("acme", name):
            if kind == "erase":
                events = self.services[name].events
                for stored in [stored for stored, (owner, _) in events.items() if owner == key]:
                    del events[stored]
            else:
                self.given_up.add((name, key))
            self.box.skip("acme", name, key, reason="accepted")

    def look(self):
        """What is there although its erasure was noted as done has to count as a wrong hit."""
        missed = []
        for name in NAMES:
            for stored, (key, _) in self.services[name].events.items():
                state = self.db.execute(
                    "SELECT d.state FROM memory_items i JOIN memory_deliveries d USING (number) "
                    "WHERE i.key = ? AND i.kind = 'erase' AND d.backend = ?", (key, name)).fetchone()
                if state != ("done",):
                    continue
                shadow = object.__new__(Shadow)
                shadow._backends = self.services
                found = Found((Hit(stored, SCOPE),))
                if shadow._keys(self.db, "acme", name, found, frozenset({SCOPE}), self.now + 1)[1] != 1:
                    missed.append((name, key, stored))
        return missed

    def settle(self):
        """All works again."""
        self.calm = True
        for name in NAMES:
            self.enable(name)
        for key in self.before:
            self.history(key)
        self.unnoticed = self.look()
        for _ in range(6):
            for name in NAMES:
                self.now += 5000
                self.box.retry("acme", name)
                self.refuses = 0.0
                while self.box.deliver(name, self.services[name]):
                    pass
                self.give_up(name)
                check = self.reconcile(name)
        return check


class Orders(unittest.TestCase):
    def test_08_every_order_ends_the_same(self):
        first = int(os.environ.get("ANVAY_FIRST", "0"))
        for seed in range(first, first + int(os.environ.get("ANVAY_ORDERS", "400"))):
            world = World(seed)
            for _ in range(world.rng.randint(5, 60)):
                world.step()
            world.settle()
            with self.subTest(seed=seed):
                self.assertEqual(world.unnoticed, [])
                for name in NAMES:
                    status, check = world.box.status("acme", name), world.reconcile(name)
                    self.assertEqual((status.watermark, check.unsolved), (status.head, 0))
                    there = sorted(key for key, _ in world.services[name].events.values())
                    wanted = {key for key in world.kept if (name, key) not in world.given_up}
                    self.assertEqual(set(there) - set(world.kept), set(), f"{name} has too much")
                    self.assertEqual(wanted - set(there), set(), f"{name} lost something")
                    self.assertEqual(len(there), len(set(there)), f"{name} has something twice")
                contents = {json.loads(row[0])["text"] for row in world.db.execute("SELECT event FROM memory_items WHERE event IS NOT NULL")}
                self.assertEqual(contents, set(world.kept))
            world.db.close()


if __name__ == "__main__":
    unittest.main()

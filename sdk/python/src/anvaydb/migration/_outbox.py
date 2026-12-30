from __future__ import annotations

import json
import random
import re
import secrets
import sqlite3
import time
from collections import Counter
from collections.abc import Callable, Iterable, Iterator, Mapping
from contextlib import contextmanager
from dataclasses import dataclass
from datetime import datetime, timezone
from typing import Any

from ._backends import Backend, Refused

SCHEMA = """
CREATE TABLE IF NOT EXISTS memory_items (
    number INTEGER PRIMARY KEY AUTOINCREMENT,
    tenant TEXT NOT NULL, key TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('event', 'erase')),
    scope TEXT, event TEXT, enqueued_at REAL NOT NULL,
    UNIQUE (tenant, key, kind)
);
CREATE INDEX IF NOT EXISTS memory_order ON memory_items (tenant, kind, number);
CREATE TABLE IF NOT EXISTS memory_deliveries (
    number INTEGER NOT NULL REFERENCES memory_items (number),
    backend TEXT NOT NULL, tenant TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('waiting', 'done', 'refused', 'skipped', 'disabled')),
    attempts INTEGER NOT NULL DEFAULT 0, next_at REAL NOT NULL DEFAULT 0,
    stored_id TEXT, note TEXT, settled_at REAL, first_done_at REAL,
    -- Whether it may be there without a known ID: 1 since a request got no answer, 2 since the
    -- application said so, 4 since one failed after its lease and the erasure. They are added up, and
    -- each ends by itself. The last one ends only by hand.
    unsure INTEGER NOT NULL DEFAULT 0, problem TEXT, accepted TEXT,
    -- What the last look at an event was of: 0 if it was not erased, or else which try of the erasure.
    checked INTEGER,
    PRIMARY KEY (number, backend)
);
CREATE INDEX IF NOT EXISTS memory_due ON memory_deliveries (backend, state, number, next_at, tenant);
CREATE INDEX IF NOT EXISTS memory_unsettled ON memory_deliveries (tenant, backend, state, number);
CREATE INDEX IF NOT EXISTS memory_stored ON memory_deliveries (backend, stored_id);
-- Other IDs that an event had or has. They stay, so that a later hit is known to be wrong.
CREATE TABLE IF NOT EXISTS memory_copies (
    number INTEGER NOT NULL, backend TEXT NOT NULL, stored_id TEXT NOT NULL,
    PRIMARY KEY (number, backend, stored_id)
);
CREATE INDEX IF NOT EXISTS memory_copy ON memory_copies (backend, stored_id);
CREATE TABLE IF NOT EXISTS memory_backends (
    tenant TEXT NOT NULL, backend TEXT NOT NULL, holds_history INTEGER NOT NULL,
    enabled TEXT NOT NULL, enabled_at REAL NOT NULL,
    PRIMARY KEY (tenant, backend)
);
CREATE TABLE IF NOT EXISTS memory_history (
    tenant TEXT PRIMARY KEY, last_number INTEGER NOT NULL, closed_at REAL NOT NULL, gaps TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS memory_checks (
    id INTEGER PRIMARY KEY AUTOINCREMENT, tenant TEXT NOT NULL, backend TEXT NOT NULL,
    watermark INTEGER NOT NULL, started_at REAL NOT NULL,
    -- The newest item and the newest entry of memory_reads when it began. Numbers, since a clock
    -- can stand still or go back.
    head INTEGER NOT NULL, route INTEGER,
    checked INTEGER -- NULL until it is complete.
);
CREATE TABLE IF NOT EXISTS memory_reads (
    id INTEGER PRIMARY KEY AUTOINCREMENT, tenant TEXT NOT NULL, backend TEXT,
    changed_at REAL NOT NULL, reason TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS memory_comparisons (
    id INTEGER PRIMARY KEY AUTOINCREMENT, tenant TEXT NOT NULL, backend TEXT NOT NULL,
    route INTEGER NOT NULL, compared_at REAL NOT NULL, error TEXT,
    hits INTEGER NOT NULL, overlap REAL, unauthorized INTEGER NOT NULL, unknown INTEGER NOT NULL,
    serving_unknown INTEGER NOT NULL,
    serving_ms REAL NOT NULL, other_ms REAL NOT NULL, cost REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS memory_compared ON memory_comparisons (tenant, backend, route);
CREATE TABLE IF NOT EXISTS memory_wrong_hits (
    id INTEGER PRIMARY KEY AUTOINCREMENT, tenant TEXT NOT NULL, backend TEXT NOT NULL,
    hits INTEGER NOT NULL, found_at REAL NOT NULL, resolved TEXT
);
"""

_FIELDS = ("scope", "modality", "observed_at", "labels")
_GIVE_UP_AFTER = 3
_DOWN_AFTER = 5
_FETCH_ATTEMPTS = 3
_ERASED = (
    "EXISTS (SELECT 1 FROM memory_items gone WHERE gone.tenant = i.tenant AND gone.key = i.key AND gone.kind = 'erase')"
)


class NotReady(Exception):
    """Reads were not switched. ``reasons`` names all that is missing."""

    def __init__(self, reasons: list[str]) -> None:
        super().__init__("; ".join(reasons))
        self.reasons = reasons


@dataclass(frozen=True)
class Status:
    """How far a backend is for one tenant."""

    waiting: int
    refused: int
    skipped: int
    #: Everything up to this number is settled.
    watermark: int
    #: The number of the newest item.
    head: int
    oldest_waiting_seconds: float


@dataclass(frozen=True)
class Check:
    """What :meth:`Outbox.reconcile` found. Up to ``watermark``, everything had arrived when it
    began. What was still on its way then is checked only if it arrived in time."""

    watermark: int
    checked: int
    missing: tuple[str, ...]
    different: tuple[str, ...]
    #: Erased, but still there.
    left_over: tuple[str, ...]
    #: All problems that are known, also from an earlier check, until a check finds them solved.
    unsolved: int

    @property
    def clean(self) -> bool:
        return self.unsolved == 0


def _instant(value: str | datetime) -> datetime:
    if isinstance(value, str):
        value = value.replace(",", ".")
        if re.search(r"\.\d{6}\d*[1-9]", value):
            raise ValueError("observed_at is more exact than a microsecond")
        # Python 3.10 reads fractions only with 3 or 6 digits.
        value = re.sub(r"\.(\d+)", lambda found: f".{found[1][:6]:0<6}", value.replace("Z", "+00:00"))
        value = datetime.fromisoformat(value)
    at = value
    if at.tzinfo is None:
        raise ValueError("observed_at needs an offset from UTC")
    return at.astimezone(timezone.utc)


def _normal(event: Mapping[str, Any]) -> dict[str, Any]:
    """The same for two events with the same meaning."""
    unknown = set(event) - {*_FIELDS, "text", "data"}
    if unknown or ("text" in event) == ("data" in event) or not {"scope", "observed_at"} <= set(event):
        raise ValueError("an event has scope, observed_at, either text or data, and maybe modality and labels")
    content = {"text": event["text"]} if "text" in event else {"data": event["data"]}
    if None in content.values():
        raise ValueError("an event needs a content")
    labels = event.get("labels", ())
    if isinstance(labels, str):
        raise ValueError("labels are a list")
    return content | {
        "scope": event["scope"],
        "modality": event.get("modality", "observation"),
        "observed_at": _instant(event["observed_at"]).isoformat(),
        "labels": sorted(set(labels)),
    }


def _written(event: Mapping[str, Any]) -> str:
    return json.dumps(_normal(event), ensure_ascii=False, sort_keys=True, allow_nan=False)


class Outbox:
    """What still has to reach each backend, in tables of the application's own database.

    **It works with SQLite.** Use one ``Outbox`` with its own connection in each thread.
    :meth:`enqueue`, :meth:`add_history` and :meth:`erase` belong to the transaction that is
    open, and the caller commits it. All others make a transaction of their own."""

    def __init__(
        self,
        connection: sqlite3.Connection,
        *,
        lease_seconds: float = 120.0,
        longest_wait: float = 300.0,
        clock: Callable[[], float] = time.time,
    ) -> None:
        if not 0 < lease_seconds < float("inf"):
            raise ValueError("lease_seconds has to be more than 0")
        self._db = connection
        self._lease, self._longest_wait, self._clock = lease_seconds, longest_wait, clock
        if getattr(connection, "autocommit", None) is False:
            raise ValueError("a connection with autocommit=False is always in a transaction: leave that out")
        # What is erased is also overwritten in the file.
        self._db.execute("PRAGMA secure_delete = ON").fetchall()

    def create_tables(self) -> None:
        if self._db.in_transaction:
            raise RuntimeError("commit the open transaction first")
        self._db.executescript(SCHEMA)

    @contextmanager
    def _own(self) -> Iterator[None]:
        if self._db.in_transaction:
            raise RuntimeError("commit the open transaction first")
        self._db.execute("BEGIN IMMEDIATE")
        try:
            yield
            # This can fail too, such as while another connection reads. As SQL, since the methods do
            # nothing for a connection with autocommit.
            self._db.execute("COMMIT")
        except BaseException:
            if self._db.in_transaction:
                self._db.execute("ROLLBACK")
            raise

    def _lock(self) -> None:
        """Takes the write lock in the caller's transaction, so that nothing that is read next
        can change before it ends."""
        self._db.execute("UPDATE memory_items SET number = number WHERE 0")
        if not self._db.in_transaction:
            raise RuntimeError("begin a transaction first")

    def _require(self, tenant: str, backend: str, since: str | None = None) -> str:
        """Fails if the backend is not enabled, such as by a typo, or if it was disabled in between.
        Returns what to give as ``since`` later."""
        enabled = self._one("SELECT enabled FROM memory_backends WHERE tenant = ? AND backend = ?", tenant, backend)
        if enabled is None or since not in (None, enabled):
            raise LookupError(f"{backend} is not enabled for {tenant}, or was disabled meanwhile")
        return enabled

    def _one(self, query: str, *values: Any) -> Any:
        row = self._db.execute(query, values).fetchone()
        return None if row is None else row[0]

    # ----- What the application stores -----

    def enable(self, tenant: str, backend: str, *, holds_history: bool) -> None:
        """Lets a tenant's events go to a backend. **Nothing goes to one that is not enabled,
        so do this only once the tenant agreed.** ``holds_history`` says that the backend may
        have events that this outbox does not know. The backend also gets all that is here.
        Repeating it changes nothing."""
        with self._own():
            present = self.backends(tenant).get(backend)
            if present is not None:
                if present != holds_history:
                    raise ValueError(f"{backend} is enabled for {tenant} with another holds_history")
                return
            self._db.execute(
                "INSERT INTO memory_backends VALUES (?, ?, ?, ?, ?)",
                (tenant, backend, holds_history, secrets.token_hex(8), self._clock()),
            )
            # Not what is erased, since that has no content any more. If it was enabled before, it
            # keeps what it has.
            # If it holds history, each may be there already, under an ID that is not known yet.
            values = {"backend": backend, "tenant": tenant, "holds": holds_history}
            self._db.execute(
                "INSERT INTO memory_deliveries (number, backend, tenant, state, unsure) "
                "SELECT number, :backend, tenant, 'waiting', 2 * :holds FROM memory_items i WHERE tenant = :tenant "
                f"AND kind = 'event' AND NOT {_ERASED} "
                "ON CONFLICT (number, backend) DO UPDATE SET state = 'waiting', next_at = 0, "
                "unsure = unsure | 2 * (:holds AND stored_id IS NULL) WHERE state = 'disabled'",
                values,
            )
            # What was erased meanwhile may still be there.
            self._db.execute(
                "INSERT INTO memory_deliveries (number, backend, tenant, state) "
                "SELECT number, :backend, tenant, 'waiting' FROM memory_items gone WHERE tenant = :tenant AND kind = 'erase' "
                "AND (:holds OR EXISTS (SELECT 1 FROM memory_items e JOIN memory_deliveries d ON d.number = e.number "
                "WHERE e.tenant = :tenant AND e.key = gone.key AND e.kind = 'event' AND d.backend = :backend AND (d.stored_id IS NOT NULL OR d.attempts > 0))) "
                "ON CONFLICT (number, backend) DO UPDATE SET state = 'waiting', next_at = 0 WHERE state = 'disabled'",
                values,
            )

    def backends(self, tenant: str) -> dict[str, bool]:
        """The backends of a tenant, and whether each holds history."""
        rows = self._db.execute("SELECT backend, holds_history FROM memory_backends WHERE tenant = ?", (tenant,))
        return {name: bool(holds) for name, holds in rows}

    def _add(self, tenant: str, key: str, kind: str, scope: str | None, event: str | None) -> int | None:
        # Before anything is written, since the caller may commit after an error.
        backends = self.backends(tenant)
        if not backends:
            raise ValueError(f"no backend is enabled for {tenant}")
        added = self._db.execute(
            "INSERT INTO memory_items (tenant, key, kind, scope, event, enqueued_at) VALUES (?, ?, ?, ?, ?, ?) "
            "ON CONFLICT DO NOTHING",
            (tenant, key, kind, scope, event, self._clock()),
        )
        if added.rowcount == 0:
            return None
        self._db.executemany(
            "INSERT INTO memory_deliveries (number, backend, tenant, state) VALUES (?, ?, ?, 'waiting')",
            [(added.lastrowid, name, tenant) for name in backends],
        )
        return added.lastrowid

    def enqueue(self, tenant: str, key: str, event: Mapping[str, Any]) -> bool:
        """Adds a new event in the open transaction. ``key`` is its ID in the application, the
        same for each backend. Put nothing personal in it, since it stays after an erasure.

        Returns whether the event is new. One that was erased is not added again. **For what a
        backend may have from before, use** :meth:`add_history`."""
        written = _written(event)
        self._lock()
        if self._is_erased(tenant, key):
            return False
        number = self._add(tenant, key, "event", event["scope"], written)
        if number is None:
            present = self._one("SELECT event FROM memory_items WHERE tenant = ? AND key = ? AND kind = 'event'", tenant, key)
            if present != written:
                raise ValueError(f"{key} is there with another content")
        return number is not None

    def add_history(self, tenant: str, key: str, event: Mapping[str, Any], *, stored: Mapping[str, str | None]) -> bool:
        """Adds an event from before the outbox, in the open transaction. ``stored`` has its ID in
        each backend that holds history, or ``None`` if it may be there under an ID that you do not
        know. Then it is sent there again under its key, to learn the ID.

        It can be repeated. Returns whether the event is new here. One that was erased is not added
        again, but erased in those backends."""
        self._lock()
        holding = {name for name, holds in self.backends(tenant).items() if holds}
        if set(stored) != holding:
            raise ValueError(f"stored has to name the backends that hold history: {', '.join(sorted(holding))}")
        if self._is_erased(tenant, key):
            # It may not be known here. Then only its IDs are kept.
            number = self._add(tenant, key, "event", event["scope"], None)
            self._db.execute(
                "UPDATE memory_deliveries SET state = 'skipped', note = 'erased before it was known' WHERE number = ?", (number,)
            )
            for name, stored_id in stored.items():
                # A backend that was enabled after the erasure did not get the event.
                self._db.execute(
                    "INSERT OR IGNORE INTO memory_deliveries (number, backend, tenant, state, note) "
                    "SELECT number, ?, tenant, 'skipped', 'erased before it was known' FROM memory_items "
                    "WHERE tenant = ? AND key = ? AND kind = 'event'",
                    (name, tenant, key),
                )
                if self._learn(tenant, key, name, stored_id):
                    # It was erased without knowing this. It is not sent again to learn its ID then.
                    self._leave_out(tenant, key, name)
                    self._erase_again(tenant, key, name)
            return False
        new = self.enqueue(tenant, key, event)
        for name, stored_id in stored.items():
            known = stored_id is not None and self._db.execute(
                "UPDATE memory_deliveries SET state = 'done', stored_id = ?, unsure = 0, settled_at = ? WHERE backend = ? AND state = 'waiting' "
                "AND attempts = 0 AND number = (SELECT number FROM memory_items WHERE tenant = ? AND key = ? AND kind = 'event')",
                (stored_id, self._clock(), name, tenant, key),
            ).rowcount
            if not known:
                self._learn(tenant, key, name, stored_id)
        return new

    def _is_erased(self, tenant: str, key: str) -> bool:
        return bool(self._one("SELECT 1 FROM memory_items WHERE tenant = ? AND key = ? AND kind = 'erase'", tenant, key))

    def _learn(self, tenant: str, key: str, backend: str, stored_id: str | None) -> bool:
        """Notes one more ID of an event, or that there may be one. Returns whether that is new."""
        if stored_id is not None:
            # This is the one that was unknown. What was also sent may be another.
            self._db.execute(
                "UPDATE memory_deliveries SET unsure = unsure & 5 WHERE backend = ? "
                "AND number = (SELECT number FROM memory_items WHERE tenant = ? AND key = ? AND kind = 'event')",
                (backend, tenant, key),
            )
            return self._add_copy(tenant, key, backend, stored_id)
        return bool(self._db.execute(
            "UPDATE memory_deliveries SET unsure = unsure | 2 WHERE backend = ? AND stored_id IS NULL AND NOT unsure & 2 "
            "AND NOT EXISTS (SELECT 1 FROM memory_copies c WHERE c.number = memory_deliveries.number AND c.backend = memory_deliveries.backend) "
            "AND number = (SELECT number FROM memory_items WHERE tenant = ? AND key = ? AND kind = 'event')",
            (backend, tenant, key),
        ).rowcount)

    def _add_copy(self, tenant: str, key: str, backend: str, stored_id: str) -> bool:
        """Keeps one more ID of an event, for its erasure. Returns whether it is new."""
        return bool(self._db.execute(
            "INSERT OR IGNORE INTO memory_copies SELECT d.number, d.backend, :stored FROM memory_deliveries d "
            "JOIN memory_items i ON i.number = d.number WHERE i.tenant = :tenant AND i.key = :key AND i.kind = 'event' "
            "AND d.backend = :backend AND d.stored_id IS NOT :stored",
            {"stored": stored_id, "tenant": tenant, "key": key, "backend": backend},
        ).rowcount)

    def erase(self, tenant: str, key: str) -> bool:
        """Erases an event everywhere, in the open transaction. Its content also leaves the
        outbox once each backend has erased it. Returns whether this is new."""
        self._lock()
        if self._add(tenant, key, "erase", None, None) is None:
            return False
        # What was never sent, or refused, is nowhere. What was tried may be there although no
        # answer came, so it is sent again to learn its ID, and then erased. If the ID is known from
        # before a repair, the erasure uses it all the same.
        self._leave_out(tenant, key)
        return True

    def _leave_out(self, tenant: str, key: str, name: str | None = None) -> None:
        """Does not send an erased event, unless it may be there under an ID that is not known."""
        self._db.execute(
            "UPDATE memory_deliveries SET state = 'skipped', note = 'erased before it was stored' "
            "WHERE (state = 'refused' OR (state = 'waiting' AND NOT unsure)) AND backend = COALESCE(?, backend) "
            "AND number = (SELECT number FROM memory_items WHERE tenant = ? AND key = ? AND kind = 'event')",
            (name, tenant, key),
        )

    def close_history(self, tenant: str, *, gaps: Iterable[str]) -> None:
        """Says that all history that can be had is in the outbox. ``gaps`` names what is not."""
        with self._own():
            head = self._one("SELECT COALESCE(MAX(number), 0) FROM memory_items WHERE tenant = ?", tenant)
            self._db.execute(
                "INSERT OR REPLACE INTO memory_history VALUES (?, ?, ?, ?)",
                (tenant, head, self._clock(), json.dumps(list(gaps))),
            )

    # ----- Delivery -----

    def deliver(self, name: str, backend: Backend, *, limit: int = 100) -> int:
        """Sends what is due to one backend, and returns how many items were settled.

        **Run this for each backend in a thread or process of its own,** so that a slow one
        does not hold up the other. Several for one backend are safe. A tenant whose requests
        fail is left for the next time, and all are if many fail."""
        settled = 0
        failures: Counter[str] = Counter()
        for _ in range(limit):
            left_out = [tenant for tenant, count in failures.items() if count >= _GIVE_UP_AFTER]
            down = settled == 0 and len(left_out) >= _DOWN_AFTER
            if down or (work := self._claim(name, left_out)) is None:
                break
            number, attempts, tenant, key, kind, unsure = work
            may_be_stored = False
            # This may have stood still since, and the backend may be disabled and emptied by now.
            if not self._one(
                "SELECT 1 FROM memory_deliveries WHERE number = ? AND backend = ? AND state = 'waiting' AND attempts = ? AND next_at > ?",
                number, name, attempts, self._clock(),
            ):
                continue
            try:
                state, stored_id, note = self._send(name, backend, tenant, key, kind)
            except Refused as error:
                state, stored_id, note = "refused", None, str(error)[:200]
                may_be_stored = error.may_be_stored
            except Exception as error:
                # Only the name, since a message could quote the event.
                self._later(number, name, attempts, tenant, key, kind, type(error).__name__)
                failures[tenant] += 1
                continue
            self._settle(number, name, attempts, tenant, key, kind, state, stored_id, note, unsure, may_be_stored)
            settled += 1
        return settled

    def _claim(self, name: str, left_out: list[str]) -> tuple[int, int, str, str, str, bool] | None:
        while True:
            now = self._clock()
            row = self._db.execute(
                "SELECT d.number, d.attempts, i.tenant, i.key, i.kind, d.unsure & 1 FROM memory_deliveries d "
                "JOIN memory_items i ON i.number = d.number "
                "WHERE d.backend = ? AND d.state = 'waiting' AND d.next_at <= ? "
                f"AND d.tenant NOT IN ({', '.join('?' * len(left_out))}) "
                # An event has to arrive before it can be erased.
                "AND (i.kind = 'event' OR NOT EXISTS (SELECT 1 FROM memory_items e JOIN memory_deliveries w "
                "ON w.number = e.number WHERE e.tenant = i.tenant AND e.key = i.key AND e.kind = 'event' "
                "AND w.backend = d.backend AND w.state = 'waiting')) "
                # The oldest first, so that new events cannot keep a retry waiting for ever.
                "ORDER BY d.number LIMIT 1",
                (name, now, *left_out),
            ).fetchone()
            if row is None:
                return None
            number, attempts, tenant, key, kind, unsure = row
            with self._own():
                # Nobody else takes it until the lease ends, also if this process dies. Until there
                # is an answer, it may be stored without a known ID.
                taken = self._db.execute(
                    "UPDATE memory_deliveries SET attempts = attempts + 1, next_at = ?, unsure = unsure | 1 "
                    "WHERE number = ? AND backend = ? AND state = 'waiting' AND attempts = ?",
                    # From now, since the wait for the lock can be long.
                    (self._clock() + self._lease, number, name, attempts),
                ).rowcount
            if taken:
                return number, attempts + 1, tenant, key, kind, bool(unsure)

    def _send(
        self, name: str, backend: Backend, tenant: str, key: str, kind: str
    ) -> tuple[str, str | None, str | None]:
        row = self._db.execute(
            "SELECT i.event, i.scope, d.number, d.stored_id, d.unsure FROM memory_items i LEFT JOIN memory_deliveries d "
            "ON d.number = i.number AND d.backend = ? WHERE i.tenant = ? AND i.key = ? AND i.kind = 'event'",
            (name, tenant, key),
        ).fetchone()
        if kind == "event":
            return "done", backend.store(tenant, key, json.loads(row[0])), None
        if row is None or row[2] is None:
            if self.backends(tenant).get(name):
                return "refused", None, "not known here: erase it there by hand, and then skip this"
            return "done", None, None
        _, scope, number, stored_id, unsure = row
        copies = [copy for (copy,) in self._db.execute(
            "SELECT stored_id FROM memory_copies WHERE number = ? AND backend = ?", (number, name)
        )]
        # Each is tried, also if another one is refused.
        refusal = None
        for copy in [stored_id, *copies]:
            try:
                if copy is not None:
                    backend.erase(tenant, copy, scope)
            except Refused as error:
                refusal = error
        if refusal is not None:
            raise refusal
        # There may be one more, such as from a repair whose answer was lost.
        if unsure:
            return "refused", None, "may be there without a known ID: erase it there by hand, and then skip this"
        return "done", None, None

    def _later(self, number: int, name: str, attempts: int, tenant: str, key: str, kind: str, note: str) -> None:
        wait = min(self._longest_wait, 2.0 ** min(attempts - 1, 30)) * random.uniform(0.5, 1.0)
        with self._own():
            noted = self._db.execute(
                "UPDATE memory_deliveries SET next_at = ?, note = ? "
                "WHERE number = ? AND backend = ? AND state = 'waiting' AND attempts = ?",
                (self._clock() + wait, note, number, name, attempts),
            ).rowcount
            if not noted and kind == "event":
                self._may_be_back(number, name, tenant, key)

    def _may_be_back(self, number: int, name: str, tenant: str, key: str) -> None:
        """A request took longer than its lease, and may have stored the event. If that was erased
        meanwhile, it may be there again, and nobody knows its ID."""
        self._db.execute(
            "UPDATE memory_deliveries SET unsure = unsure | 4 WHERE number = ? AND backend = ? AND state != 'waiting' "
            "AND EXISTS (SELECT 1 FROM memory_items WHERE tenant = ? AND key = ? AND kind = 'erase')",
            (number, name, tenant, key),
        )
        if self._one("SELECT changes()"):
            self._erase_again(tenant, key, name)

    def _erase_again(self, tenant: str, key: str, name: str) -> None:
        """An erasure that is under way does not count then. If the backend is disabled, this waits
        until it is enabled again."""
        self._db.execute(
            "UPDATE memory_deliveries SET state = ?, next_at = 0, attempts = attempts + 1 WHERE backend = ? "
            "AND number = (SELECT number FROM memory_items WHERE tenant = ? AND key = ? AND kind = 'erase')",
            ("waiting" if name in self.backends(tenant) else "disabled", name, tenant, key),
        )

    def _settle(
        self, number: int, name: str, attempts: int, tenant: str, key: str, kind: str,
        state: str, stored_id: str | None, note: str | None, unsure: bool, may_be_stored: bool,
    ) -> None:
        with self._own():
            erase = self._db.execute(
                "SELECT number FROM memory_items WHERE tenant = ? AND key = ? AND kind = 'erase'", (tenant, key)
            ).fetchone()
            if state == "refused" and kind == "event" and erase is not None:
                state = "skipped"
            if state == "done" and stored_id is not None:
                # The ID from before a repair, or from another worker, may still be valid.
                self._db.execute(
                    "INSERT OR IGNORE INTO memory_copies SELECT number, backend, stored_id FROM memory_deliveries "
                    "WHERE number = ? AND backend = ? AND stored_id != ?",
                    (number, name, stored_id),
                )
            noted = self._db.execute(
                "UPDATE memory_deliveries SET state = :state, stored_id = COALESCE(:stored, stored_id), note = :note, unsure = CASE WHEN :state = 'done' THEN unsure & 4 ELSE unsure & 6 | :unsure END, "
                "settled_at = COALESCE(:now, settled_at), "
                # If an erasure is repeated, what was served since the first one was still wrong.
                "first_done_at = COALESCE(first_done_at, :now) "
                # If the lease has ended and another worker took it, that one notes the result.
                "WHERE number = :number AND backend = :backend AND state = 'waiting' AND attempts = :attempts",
                {
                    "state": state, "stored": stored_id, "note": note, "unsure": unsure or may_be_stored,
                    "now": self._clock() if state == "done" else None,
                    "number": number, "backend": name, "attempts": attempts,
                },
            ).rowcount
            if not noted and kind == "event" and state == "done" and erase is not None:
                # This took longer than its lease, and the event may be erased by now. So it may have
                # been stored again, and is erased again.
                late = self._db.execute(
                    "UPDATE memory_deliveries SET state = 'done', stored_id = ?, unsure = unsure & 4 "
                    "WHERE number = ? AND backend = ? AND state != 'waiting'",
                    (stored_id, number, name),
                ).rowcount
                if late:
                    self._erase_again(tenant, key, name)
                else:
                    # Another worker is sending it. The erasure comes after that, and needs this ID too.
                    self._add_copy(tenant, key, name, stored_id)
            elif not noted and kind == "event" and may_be_stored:
                self._may_be_back(number, name, tenant, key)
            elif not noted and stored_id is not None:
                # It was disabled meanwhile, or another worker was faster. A later erasure needs this ID.
                self._add_copy(tenant, key, name, stored_id)
                self._db.execute(
                    "UPDATE memory_deliveries SET unsure = unsure & 4 "
                    "WHERE number = ? AND backend = ? AND state = 'disabled' AND attempts = ?",
                    (number, name, attempts),
                )
            self._forget(tenant, key)

    def _forget(self, tenant: str, key: str) -> None:
        """Removes the content of an erased event once no backend needs it for that."""
        self._db.execute(
            "UPDATE memory_items SET event = NULL WHERE tenant = :tenant AND key = :key AND kind = 'event' "
            "AND EXISTS (SELECT 1 FROM memory_items WHERE tenant = :tenant AND key = :key AND kind = 'erase') "
            "AND NOT EXISTS (SELECT 1 FROM memory_items i JOIN memory_deliveries d ON d.number = i.number "
            "WHERE i.tenant = :tenant AND i.key = :key AND d.state IN ('waiting', 'refused'))",
            {"tenant": tenant, "key": key},
        )
        # What a backend said when it refused the event could quote it.
        self._db.execute(
            "UPDATE memory_deliveries SET note = NULL WHERE note IS NOT NULL AND number = "
            "(SELECT number FROM memory_items WHERE tenant = ? AND key = ? AND kind = 'event' AND event IS NULL)",
            (tenant, key),
        )

    def retry(self, tenant: str, backend: str) -> int:
        """Sends again what the backend refused, once the reason is gone."""
        with self._own():
            return self._db.execute(
                "UPDATE memory_deliveries SET state = 'waiting', next_at = 0 "
                "WHERE tenant = ? AND backend = ? AND state = 'refused'",
                (tenant, backend),
            ).rowcount

    def skip(self, tenant: str, backend: str, key: str, *, reason: str) -> None:
        """Accepts that a backend never gets what it refused. This is a gap that stays."""
        with self._own():
            skipped = self._db.execute(
                "UPDATE memory_deliveries SET state = 'skipped', note = :reason, problem = NULL, settled_at = :now, "
                "first_done_at = COALESCE(first_done_at, :now) "
                "WHERE backend = :backend AND state = 'refused' "
                "AND number IN (SELECT number FROM memory_items WHERE tenant = :tenant AND key = :key)",
                {"reason": reason, "now": self._clock(), "backend": backend, "tenant": tenant, "key": key},
            ).rowcount
            if not skipped:
                raise LookupError(f"{backend} did not refuse {key}")
            self._forget(tenant, key)

    def refused(self, tenant: str, backend: str) -> list[tuple[str, str, str]]:
        """Key, kind and reason of what the backend refused."""
        return self._db.execute(
            "SELECT i.key, i.kind, d.note FROM memory_deliveries d JOIN memory_items i ON i.number = d.number "
            "WHERE d.tenant = ? AND d.backend = ? AND d.state = 'refused' ORDER BY d.number",
            (tenant, backend),
        ).fetchall()

    def status(self, tenant: str, backend: str) -> Status:
        self._require(tenant, backend)
        counts = dict(
            self._db.execute(
                "SELECT state, COUNT(*) FROM memory_deliveries WHERE tenant = ? AND backend = ? GROUP BY state",
                (tenant, backend),
            )
        )
        head = self._one("SELECT COALESCE(MAX(number), 0) FROM memory_items WHERE tenant = ?", tenant)
        first, since = self._db.execute(
            "SELECT MIN(d.number), MIN(CASE WHEN d.state = 'waiting' THEN i.enqueued_at END) "
            "FROM memory_deliveries d JOIN memory_items i ON i.number = d.number "
            "WHERE d.tenant = ? AND d.backend = ? AND d.state IN ('waiting', 'refused')",
            (tenant, backend),
        ).fetchone()
        return Status(
            waiting=counts.get("waiting", 0),
            refused=counts.get("refused", 0),
            skipped=counts.get("skipped", 0),
            watermark=head if first is None else first - 1,
            head=head,
            oldest_waiting_seconds=0.0 if since is None else max(0.0, self._clock() - since),
        )

    # ----- Reconciliation -----

    def reconcile(self, tenant: str, name: str, backend: Backend, *, repair: bool = False) -> Check:
        """Reads each event that has arrived from the backend, and compares it. With
        ``repair``, what is missing is sent again, and what is left over is erased again. Then
        deliver that, and check once more.

        Only the newest check counts. One that still runs when another begins ends with a ``RuntimeError``."""
        since = self._require(tenant, name)
        with self._own():
            self._require(tenant, name, since)
            status = self.status(tenant, name)
            watermark = status.watermark
            check = self._db.execute(
                "INSERT INTO memory_checks (tenant, backend, watermark, started_at, head, route) "
                "VALUES (?, ?, ?, ?, ?, (SELECT MAX(id) FROM memory_reads WHERE tenant = ?))",
                (tenant, name, watermark, self._clock(), status.head, tenant),
            ).lastrowid
        found: dict[str, list[str]] = {"missing": [], "different": [], "left_over": []}
        checked = last = 0
        while rows := self._db.execute(
            "SELECT number, key FROM memory_items WHERE tenant = ? AND kind = 'event' "
            "AND number > ? AND number <= ? ORDER BY number LIMIT 200",
            (tenant, last, status.head),
        ).fetchall():
            last = rows[-1][0]
            seen = [(number, key, *self._compare(tenant, name, backend, number, since)) for number, key in rows]
            with self._own():
                # It may have been disabled meanwhile, and then nothing may be sent again.
                self._require(tenant, name, since)
                self._newest(tenant, name, check)
                for number, key, verdict, was_erased, version in seen:
                    if verdict is None or not self._note(number, name, verdict, was_erased, version, repair):
                        continue
                    checked += 1
                    if verdict in found:
                        found[verdict].append(key)
        with self._own():
            self._require(tenant, name, since)
            self._newest(tenant, name, check)
            self._db.execute("UPDATE memory_checks SET checked = ? WHERE id = ?", (checked, check))
            unsolved = self._unsolved(tenant, name)
        return Check(watermark, checked, *(tuple(found[kind]) for kind in ("missing", "different", "left_over")), unsolved)

    def _newest(self, tenant: str, name: str, check: int | None) -> None:
        """What an older check saw must not replace what a newer one found."""
        if check != self._one("SELECT MAX(id) FROM memory_checks WHERE tenant = ? AND backend = ?", tenant, name):
            raise RuntimeError(f"another check of {name} for {tenant} has begun")

    def _unsolved(self, tenant: str, name: str) -> int:
        return self._one(
            "SELECT COUNT(*) FROM memory_deliveries WHERE tenant = ? AND backend = ? AND problem IS NOT NULL", tenant, name
        )

    def _note(self, number: int, name: str, verdict: str, was_erased: bool, version: int, repair: bool) -> bool:
        """Returns false if the event was erased, or its erasure was sent again, in between, so that
        the verdict means nothing."""
        noted = self._db.execute(
            "UPDATE memory_deliveries SET checked = ?, problem = ? WHERE number = ? AND backend = ? AND (state = 'done' OR ?) "
            f"AND ? = (SELECT {_ERASED} FROM memory_items i WHERE i.number = memory_deliveries.number) "
            "AND (NOT ? OR ? = (SELECT w.attempts FROM memory_items i "
            "JOIN memory_items e ON e.tenant = i.tenant AND e.key = i.key AND e.kind = 'erase' JOIN memory_deliveries w ON w.number = e.number AND w.backend = memory_deliveries.backend "
            "AND w.state IN ('done', 'skipped') WHERE i.number = memory_deliveries.number))",
            (version, None if verdict == "same" else verdict, number, name, was_erased, was_erased, was_erased, version),
        ).rowcount
        if noted and repair and verdict == "missing":
            self._db.execute(
                "UPDATE memory_deliveries SET state = 'waiting', next_at = 0 WHERE number = ? AND backend = ?", (number, name)
            )
        if noted and repair and verdict == "left_over":
            self._db.execute(
                "UPDATE memory_deliveries SET state = 'waiting', next_at = 0 WHERE backend = ? AND number = "
                "(SELECT e.number FROM memory_items e JOIN memory_items i ON i.tenant = e.tenant AND i.key = e.key "
                "WHERE i.number = ? AND e.kind = 'erase')",
                (name, number),
            )
        return bool(noted)

    def _compare(
        self, tenant: str, name: str, backend: Backend, number: int, since: str
    ) -> tuple[str | None, bool, int]:
        """The verdict, or ``None`` if there is nothing to compare, whether it is erased, and how
        often that was tried."""
        event, state, stored_id, accepted, is_erased, erasure, erased_attempts = self._db.execute(
            f"SELECT i.event, d.state, d.stored_id, d.accepted, {_ERASED}, w.state, w.attempts FROM memory_items i "
            "LEFT JOIN memory_deliveries d ON d.number = i.number AND d.backend = :backend "
            "LEFT JOIN memory_items e ON e.tenant = i.tenant AND e.key = i.key AND e.kind = 'erase' "
            "LEFT JOIN memory_deliveries w ON w.number = e.number AND w.backend = :backend WHERE i.number = :number",
            {"backend": name, "number": number},
        ).fetchone()
        copies = [copy for (copy,) in self._db.execute(
            "SELECT stored_id FROM memory_copies WHERE number = ? AND backend = ?", (number, name)
        )] if is_erased else []
        if (stored_id is None and not copies) or (erasure not in ("done", "skipped") if is_erased else state != "done"):
            return None, bool(is_erased), 0
        if is_erased:
            for copy in [stored_id, *copies]:
                if copy is not None and self._fetch(tenant, name, backend, copy, since) is not None:
                    return "left_over", True, erased_attempts
            return "same", True, erased_attempts
        stored = self._fetch(tenant, name, backend, stored_id, since)
        if stored is None:
            return "missing", False, 0
        try:
            same = accepted or _written(stored) == event
        except (AttributeError, KeyError, TypeError, ValueError):
            same = False
        # As text, since `True == 1` in Python.
        return ("same" if same else "different"), False, 0

    def _fetch(self, tenant: str, name: str, backend: Backend, stored_id: str, since: str) -> Mapping[str, Any] | None:
        for attempt in range(_FETCH_ATTEMPTS):
            # Nothing more is asked once it is disabled.
            self._require(tenant, name, since)
            try:
                return backend.fetch(tenant, stored_id)
            except Exception:
                if attempt == _FETCH_ATTEMPTS - 1:
                    raise
                time.sleep(0.2 * 2**attempt)
        raise AssertionError("not reached")

    def accept_differences(self, tenant: str, backend: str, *, reason: str) -> list[str]:
        """Accepts all events that the last check found different, and returns their keys. Look
        at each kind of difference first: these events are never compared again."""
        with self._own():
            keys = [key for (key,) in self._db.execute(
                "SELECT i.key FROM memory_deliveries d JOIN memory_items i ON i.number = d.number "
                "WHERE d.tenant = ? AND d.backend = ? AND d.problem = 'different' ORDER BY d.number", (tenant, backend))]
            self._db.execute(
                "UPDATE memory_deliveries SET problem = NULL, accepted = ? WHERE tenant = ? AND backend = ? AND problem = 'different'",
                (reason, tenant, backend),
            )
        return keys

    # ----- Reads -----

    def _route(self, tenant: str) -> tuple[int, str | None, float]:
        row = self._db.execute(
            "SELECT id, backend, changed_at FROM memory_reads WHERE tenant = ? ORDER BY id DESC LIMIT 1", (tenant,)
        ).fetchone()
        if row is None:
            raise LookupError(f"start_reads was not called for {tenant}")
        return row

    def route(self, tenant: str) -> str | None:
        """The backend to read from now. ``None`` means that reads are stopped. Ask before each
        read, so that a stop works at once."""
        return self._route(tenant)[1]

    def _read_from(self, tenant: str, backend: str | None, reason: str) -> None:
        self._db.execute(
            "INSERT INTO memory_reads (tenant, backend, changed_at, reason) VALUES (?, ?, ?, ?)",
            (tenant, backend, self._clock(), reason),
        )

    def start_reads(self, tenant: str, backend: str) -> None:
        """Says where the tenant reads from before the move."""
        with self._own():
            if self._one("SELECT 1 FROM memory_reads WHERE tenant = ?", tenant):
                raise ValueError("reads have started: use switch_reads")
            if backend not in self.backends(tenant):
                raise ValueError(f"{backend} is not enabled for {tenant}")
            self._read_from(tenant, backend, "start")

    def stop_reads(self, tenant: str, *, reason: str) -> None:
        """Stops all reads of a tenant at once, such as after it got what it may not see."""
        with self._own():
            self._read_from(tenant, None, reason)

    def _found_wrong(self, tenant: str, backend: str, hits: int) -> None:
        """In the open transaction. The reads stop if they come from this backend now."""
        self._db.execute(
            "INSERT INTO memory_wrong_hits (tenant, backend, hits, found_at) VALUES (?, ?, ?, ?)",
            (tenant, backend, hits, self._clock()),
        )
        if self.route(tenant) == backend:
            self._read_from(tenant, None, f"{backend} returned {hits} hits that {tenant} may not see")

    def resolve_wrong_hits(self, tenant: str, backend: str, *, reason: str) -> int:
        """Says why the wrong hits of a backend cannot happen again. Until then, no reads are
        switched to it. This starts no reads."""
        with self._own():
            return self._db.execute(
                "UPDATE memory_wrong_hits SET resolved = ? WHERE tenant = ? AND backend = ? AND resolved IS NULL",
                (reason, tenant, backend),
            ).rowcount

    def switch_reads(
        self, tenant: str, to: str, *, reason: str, comparisons: int, check_age_seconds: float = 3600.0
    ) -> None:
        """Reads from another backend from now on. Raises :class:`NotReady` unless it has
        everything, a check of that is clean and not old, and at least this many comparisons were
        made since the last change. Use 0 to go back. A hit that the tenant may not see blocks it
        until :meth:`resolve_wrong_hits`.

        Nothing may be waiting at that moment, so repeat it a few times if events keep coming.
        What the application stored after the check began is not checked."""
        with self._own():
            reasons = self._obstacles(tenant, to, comparisons, check_age_seconds)
            if reasons:
                raise NotReady(reasons)
            self._read_from(tenant, to, reason)

    def _obstacles(self, tenant: str, to: str, comparisons: int, check_age: float) -> list[str]:
        route = self._route(tenant)[0]
        holds_history = self.backends(tenant).get(to)
        if holds_history is None:
            return [f"{to} is not enabled for {tenant}"]
        reasons = []
        status = self.status(tenant, to)
        if status.watermark < status.head:
            reasons.append(f"{to} lacks {status.waiting} waiting and {status.refused} refused items")
        history = self._one("SELECT last_number FROM memory_history WHERE tenant = ?", tenant)
        if history is None and not holds_history:
            reasons.append("the history is not closed")
        check = self._db.execute(
            "SELECT watermark, started_at, checked, head, route FROM memory_checks WHERE tenant = ? AND backend = ? ORDER BY id DESC LIMIT 1",
            (tenant, to),
        ).fetchone()
        # Less than 0 if the clock went back. Then nobody knows how old it is.
        age = -1.0 if check is None else self._clock() - check[1]
        if check is None or check[0] < (history or 0) or check[4] != route or not 0 <= age <= check_age:
            reasons.append(f"{to} was not reconciled lately")
        elif check[2] is None:
            reasons.append(f"the last check of {to} did not end")
        else:
            unchecked = self._one(
                "SELECT COUNT(*) FROM memory_deliveries d JOIN memory_items i ON i.number = d.number "
                "WHERE d.tenant = ? AND d.backend = ? AND i.kind = 'event' AND d.state = 'done' "
                f"AND d.checked IS NULL AND i.number <= ? AND NOT {_ERASED}",
                tenant, to, check[3],
            )
            unchecked += self._one(
                # An erasure from before the check, which was carried out only after its event was looked at.
                "SELECT COUNT(*) FROM memory_items e JOIN memory_deliveries w ON w.number = e.number "
                "JOIN memory_items i ON i.tenant = e.tenant AND i.key = e.key AND i.kind = 'event' "
                "JOIN memory_deliveries d ON d.number = i.number AND d.backend = w.backend "
                "AND (d.stored_id IS NOT NULL OR EXISTS (SELECT 1 FROM memory_copies c WHERE c.number = d.number AND c.backend = d.backend)) "
                "WHERE e.tenant = ? AND e.kind = 'erase' AND w.backend = ? AND e.number <= ? "
                "AND d.checked IS NOT w.attempts",
                tenant, to, check[3],
            )
            if unchecked:
                reasons.append(f"the last check of {to} left out {unchecked} events")
        if unsolved := self._unsolved(tenant, to):
            reasons.append(f"{to} has {unsolved} problems that a check found")
        made = self._one(
            "SELECT COUNT(*) FROM memory_comparisons WHERE tenant = ? AND backend = ? AND route = ? AND error IS NULL",
            tenant, to, route,
        )
        wrong = self._one(
            "SELECT COALESCE(SUM(hits), 0) FROM memory_wrong_hits WHERE tenant = ? AND backend = ? AND resolved IS NULL",
            tenant, to,
        )
        if made < comparisons:
            reasons.append(f"only {made} of {comparisons} comparisons were made")
        if wrong:
            reasons.append(f"{to} returned {wrong} hits that {tenant} may not see")
        return reasons

    def disable(self, tenant: str, backend: str) -> None:
        """Sends nothing more to a backend. **Later erasures do not reach it either.** So wait
        for ``lease_seconds``, until no request is under way, and then delete all that it has of
        the tenant."""
        with self._own():
            if self._one("SELECT 1 FROM memory_reads WHERE tenant = ?", tenant) and self._route(tenant)[1] == backend:
                raise ValueError(f"{tenant} still reads from {backend}")
            pending = self._one(
                "SELECT COUNT(*) FROM memory_deliveries d JOIN memory_items i ON i.number = d.number "
                "WHERE d.tenant = ? AND d.backend = ? AND i.kind = 'erase' AND d.state IN ('waiting', 'refused')",
                tenant,
                backend,
            )
            if pending:
                raise ValueError(f"{pending} erasures have not reached {backend}")
            self._db.execute(
                "UPDATE memory_deliveries SET state = 'disabled' "
                "WHERE tenant = ? AND backend = ? AND state IN ('waiting', 'refused')",
                (tenant, backend),
            )
            # What it had may be deleted now, so no earlier check or comparison counts.
            self._db.execute(
                "UPDATE memory_deliveries SET checked = NULL, problem = NULL WHERE tenant = ? AND backend = ?",
                (tenant, backend),
            )
            for table in ("memory_checks", "memory_comparisons"):
                self._db.execute(f"DELETE FROM {table} WHERE tenant = ? AND backend = ?", (tenant, backend))
            self._db.execute("DELETE FROM memory_backends WHERE tenant = ? AND backend = ?", (tenant, backend))

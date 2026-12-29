from __future__ import annotations

import json
import random
import re
import sqlite3
import time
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
CREATE TABLE IF NOT EXISTS memory_deliveries (
    number INTEGER NOT NULL REFERENCES memory_items (number),
    backend TEXT NOT NULL, tenant TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('waiting', 'done', 'refused', 'skipped')),
    attempts INTEGER NOT NULL DEFAULT 0, next_at REAL NOT NULL DEFAULT 0,
    stored_id TEXT, note TEXT, settled_at REAL,
    PRIMARY KEY (number, backend)
);
CREATE INDEX IF NOT EXISTS memory_due ON memory_deliveries (backend, state, next_at, number);
CREATE INDEX IF NOT EXISTS memory_unsettled ON memory_deliveries (tenant, backend, state, number);
CREATE INDEX IF NOT EXISTS memory_stored ON memory_deliveries (backend, stored_id);
CREATE TABLE IF NOT EXISTS memory_backends (
    tenant TEXT NOT NULL, backend TEXT NOT NULL, holds_history INTEGER NOT NULL,
    PRIMARY KEY (tenant, backend)
);
CREATE TABLE IF NOT EXISTS memory_history (
    tenant TEXT PRIMARY KEY, last_number INTEGER NOT NULL, closed_at REAL NOT NULL, gaps TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS memory_checks (
    id INTEGER PRIMARY KEY AUTOINCREMENT, tenant TEXT NOT NULL, backend TEXT NOT NULL,
    watermark INTEGER NOT NULL, checked_at REAL NOT NULL, checked INTEGER NOT NULL,
    missing INTEGER NOT NULL, different INTEGER NOT NULL, left_over INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS memory_reads (
    id INTEGER PRIMARY KEY AUTOINCREMENT, tenant TEXT NOT NULL, backend TEXT,
    changed_at REAL NOT NULL, reason TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS memory_comparisons (
    id INTEGER PRIMARY KEY AUTOINCREMENT, tenant TEXT NOT NULL, backend TEXT NOT NULL,
    route INTEGER NOT NULL, compared_at REAL NOT NULL, failed INTEGER NOT NULL,
    overlap REAL, unauthorized INTEGER NOT NULL, unknown INTEGER NOT NULL,
    serving_ms REAL NOT NULL, other_ms REAL NOT NULL, cost REAL NOT NULL
);
"""

_FIELDS = ("scope", "modality", "observed_at", "labels")
_GIVE_UP_AFTER = 5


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
    """What :meth:`Outbox.reconcile` found up to ``watermark``."""

    watermark: int
    checked: int
    missing: tuple[str, ...]
    different: tuple[str, ...]
    #: Erased, but still there.
    left_over: tuple[str, ...]

    @property
    def clean(self) -> bool:
        return not (self.missing or self.different or self.left_over)


def _instant(value: str | datetime) -> datetime:
    if isinstance(value, str):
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
    return content | {
        "scope": event["scope"],
        "modality": event.get("modality", "observation"),
        "observed_at": _instant(event["observed_at"]).isoformat(),
        "labels": sorted(set(event.get("labels", ()))),
    }


class Outbox:
    """What still has to reach each backend, in tables of the application's own database.

    **It works with SQLite.** Use one ``Outbox`` with its own connection in each thread.
    :meth:`enqueue` and :meth:`erase` belong to the transaction that is open, and the caller
    commits it. All others make a transaction of their own."""

    def __init__(
        self,
        connection: sqlite3.Connection,
        *,
        lease_seconds: float = 120.0,
        longest_wait: float = 300.0,
        clock: Callable[[], float] = time.time,
    ) -> None:
        self._db = connection
        self._lease, self._longest_wait, self._clock = lease_seconds, longest_wait, clock

    def create_tables(self) -> None:
        self._db.executescript(SCHEMA)

    @contextmanager
    def _own(self) -> Iterator[None]:
        if self._db.in_transaction:
            raise RuntimeError("commit the open transaction first")
        self._db.execute("BEGIN IMMEDIATE")
        try:
            yield
        except BaseException:
            self._db.rollback()
            raise
        self._db.commit()

    def _one(self, query: str, *values: Any) -> Any:
        row = self._db.execute(query, values).fetchone()
        return None if row is None else row[0]

    # ----- What the application stores -----

    def enable(self, tenant: str, backend: str, *, holds_history: bool) -> None:
        """Lets a tenant's events go to a backend. **Nothing goes to one that is not enabled,
        so do this only once the tenant agreed.** ``holds_history`` says that the backend may
        have events that this outbox does not know. The backend also gets all that is here."""
        with self._own():
            self._db.execute(
                "INSERT INTO memory_backends VALUES (?, ?, ?)", (tenant, backend, holds_history)
            )
            # Not what is erased, since that has no content any more. If it was enabled before, it
            # keeps what it has.
            self._db.execute(
                "INSERT INTO memory_deliveries (number, backend, tenant, state) "
                "SELECT number, ?, tenant, 'waiting' FROM memory_items item WHERE tenant = ? AND kind = 'event' "
                "AND NOT EXISTS (SELECT 1 FROM memory_items gone WHERE gone.tenant = item.tenant "
                "AND gone.key = item.key AND gone.kind = 'erase') "
                "ON CONFLICT DO UPDATE SET state = 'waiting', next_at = 0 WHERE state = 'skipped' AND note = 'disabled'",
                (backend, tenant),
            )
            # What was erased meanwhile may still be there.
            self._db.execute(
                "INSERT INTO memory_deliveries (number, backend, tenant, state) "
                "SELECT number, ?1, tenant, 'waiting' FROM memory_items gone WHERE tenant = ?2 AND kind = 'erase' "
                "AND (?3 OR EXISTS (SELECT 1 FROM memory_items e JOIN memory_deliveries d ON d.number = e.number "
                "WHERE e.tenant = ?2 AND e.key = gone.key AND e.kind = 'event' AND d.backend = ?1 AND (d.state = 'done' OR d.attempts > 0))) "
                "ON CONFLICT DO NOTHING",
                (backend, tenant, holds_history),
            )

    def backends(self, tenant: str) -> dict[str, bool]:
        """The backends of a tenant, and whether each holds history."""
        rows = self._db.execute("SELECT backend, holds_history FROM memory_backends WHERE tenant = ?", (tenant,))
        return {name: bool(holds) for name, holds in rows}

    def _add(self, tenant: str, key: str, kind: str, scope: str | None, event: str | None) -> int | None:
        added = self._db.execute(
            "INSERT INTO memory_items (tenant, key, kind, scope, event, enqueued_at) VALUES (?, ?, ?, ?, ?, ?) "
            "ON CONFLICT DO NOTHING",
            (tenant, key, kind, scope, event, self._clock()),
        )
        if added.rowcount == 0:
            return None
        backends = self.backends(tenant)
        if not backends:
            raise ValueError(f"no backend is enabled for {tenant}")
        self._db.executemany(
            "INSERT INTO memory_deliveries (number, backend, tenant, state) VALUES (?, ?, ?, 'waiting')",
            [(added.lastrowid, name, tenant) for name in backends],
        )
        return added.lastrowid

    def enqueue(
        self, tenant: str, key: str, event: Mapping[str, Any], *, stored: Mapping[str, str] | None = None
    ) -> bool:
        """Adds an event in the open transaction. ``key`` is its ID in the application, the same
        for each backend. Put nothing personal in it, since it stays after an erasure.

        For history, ``stored`` has the ID in each backend that has the event already. Returns
        whether the event is new. One that was erased is not added again."""
        written = json.dumps(_normal(event), ensure_ascii=False, sort_keys=True, allow_nan=False)
        erased = self._one("SELECT 1 FROM memory_items WHERE tenant = ? AND key = ? AND kind = 'erase'", tenant, key)
        if erased:
            return False
        number = self._add(tenant, key, "event", event["scope"], written)
        if number is None:
            present = self._one("SELECT event FROM memory_items WHERE tenant = ? AND key = ? AND kind = 'event'", tenant, key)
            if present != written:
                raise ValueError(f"{key} is there with another content")
        for name, stored_id in (stored or {}).items():
            # Also for an event that is there, but was not sent yet.
            self._db.execute(
                "UPDATE memory_deliveries SET state = 'done', stored_id = ? WHERE backend = ? AND state = 'waiting' "
                "AND attempts = 0 AND number = (SELECT number FROM memory_items WHERE tenant = ? AND key = ? AND kind = 'event')",
                (stored_id, name, tenant, key),
            )
        return number is not None

    def erase(self, tenant: str, key: str) -> bool:
        """Erases an event everywhere, in the open transaction. Its content also leaves the
        outbox once each backend has erased it. Returns whether this is new."""
        if self._add(tenant, key, "erase", None, None) is None:
            return False
        # What was never sent, or refused, is nowhere. What was tried may be there although no
        # answer came, so it is sent again to learn its ID, and then erased.
        self._db.execute(
            "UPDATE memory_deliveries SET state = 'skipped', note = 'erased before it was stored' "
            "WHERE (state = 'refused' OR (state = 'waiting' AND attempts = 0)) "
            "AND number = (SELECT number FROM memory_items WHERE tenant = ? AND key = ? AND kind = 'event')",
            (tenant, key),
        )
        return True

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
        does not hold up the other. Several for one backend are safe. It stops early if the
        backend fails several times in a row."""
        settled = failures = 0
        for _ in range(limit):
            if failures == _GIVE_UP_AFTER or (work := self._claim(name)) is None:
                break
            number, attempts, tenant, key, kind = work
            try:
                state, stored_id, note = self._send(name, backend, tenant, key, kind)
            except Refused as error:
                state, stored_id, note = "refused", None, str(error)[:200]
            except Exception as error:
                # Only the name, since a message could quote the event.
                self._later(number, name, attempts, type(error).__name__)
                failures += 1
                continue
            failures = 0
            self._settle(number, name, tenant, key, state, stored_id, note)
            settled += 1
        return settled

    def _claim(self, name: str) -> tuple[int, int, str, str, str] | None:
        while True:
            now = self._clock()
            row = self._db.execute(
                "SELECT d.number, d.attempts, i.tenant, i.key, i.kind FROM memory_deliveries d "
                "JOIN memory_items i ON i.number = d.number "
                "WHERE d.backend = ? AND d.state = 'waiting' AND d.next_at <= ? "
                # An event has to arrive before it can be erased.
                "AND (i.kind = 'event' OR NOT EXISTS (SELECT 1 FROM memory_items e JOIN memory_deliveries w "
                "ON w.number = e.number WHERE e.tenant = i.tenant AND e.key = i.key AND e.kind = 'event' "
                "AND w.backend = d.backend AND w.state = 'waiting')) "
                "ORDER BY d.next_at, d.number LIMIT 1",
                (name, now),
            ).fetchone()
            if row is None:
                return None
            number, attempts, tenant, key, kind = row
            with self._own():
                # Nobody else takes it until the lease ends, also if this process dies.
                taken = self._db.execute(
                    "UPDATE memory_deliveries SET attempts = attempts + 1, next_at = ? "
                    "WHERE number = ? AND backend = ? AND state = 'waiting' AND attempts = ?",
                    (now + self._lease, number, name, attempts),
                ).rowcount
            if taken:
                return number, attempts + 1, tenant, key, kind

    def _send(
        self, name: str, backend: Backend, tenant: str, key: str, kind: str
    ) -> tuple[str, str | None, str | None]:
        row = self._db.execute(
            "SELECT i.event, i.scope, d.state, d.stored_id, d.attempts, d.note FROM memory_items i LEFT JOIN memory_deliveries d "
            "ON d.number = i.number AND d.backend = ? WHERE i.tenant = ? AND i.key = ? AND i.kind = 'event'",
            (name, tenant, key),
        ).fetchone()
        if kind == "event":
            return "done", backend.store(tenant, key, json.loads(row[0])), None
        if row is None or row[2] is None:
            if self.backends(tenant).get(name):
                return "refused", None, "not known here: erase it there by hand, and then skip this"
            return "done", None, None
        _, scope, was, stored_id, attempts, note = row
        if was == "done":
            backend.erase(tenant, stored_id, scope)
        elif note == "disabled" and attempts:
            return "refused", None, "may be there without a known ID: erase it there by hand, and then skip this"
        return "done", None, None

    def _later(self, number: int, name: str, attempts: int, note: str) -> None:
        wait = min(self._longest_wait, 2.0 ** min(attempts - 1, 30)) * random.uniform(0.5, 1.0)
        with self._own():
            self._db.execute(
                "UPDATE memory_deliveries SET next_at = ?, note = ? "
                "WHERE number = ? AND backend = ? AND state = 'waiting' AND attempts = ?",
                (self._clock() + wait, note, number, name, attempts),
            )

    def _settle(
        self, number: int, name: str, tenant: str, key: str, state: str, stored_id: str | None, note: str | None
    ) -> None:
        with self._own():
            erased = self._one("SELECT number FROM memory_items WHERE tenant = ? AND key = ? AND kind = 'erase'", tenant, key)
            if state == "refused" and erased not in (None, number):
                state = "skipped"
            self._db.execute(
                "UPDATE memory_deliveries SET state = ?, stored_id = ?, note = ?, settled_at = ? "
                "WHERE number = ? AND backend = ? AND state = 'waiting'",
                (state, stored_id, note, self._clock(), number, name),
            )
            self._forget(tenant, key)

    def _forget(self, tenant: str, key: str) -> None:
        """Removes the content of an erased event once no backend needs it for that."""
        self._db.execute(
            "UPDATE memory_items SET event = NULL WHERE tenant = ?1 AND key = ?2 AND kind = 'event' "
            "AND EXISTS (SELECT 1 FROM memory_items WHERE tenant = ?1 AND key = ?2 AND kind = 'erase') "
            "AND NOT EXISTS (SELECT 1 FROM memory_items i JOIN memory_deliveries d ON d.number = i.number "
            "WHERE i.tenant = ?1 AND i.key = ?2 AND d.state IN ('waiting', 'refused'))",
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
                "UPDATE memory_deliveries SET state = 'skipped', note = ? WHERE backend = ? AND state = 'refused' "
                "AND number IN (SELECT number FROM memory_items WHERE tenant = ? AND key = ?)",
                (reason, backend, tenant, key),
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
        """Reads each event up to the watermark from the backend, and compares it. With
        ``repair``, an event that is missing is sent again."""
        watermark = self.status(tenant, name).watermark
        found: dict[str, list[str]] = {"missing": [], "different": [], "left_over": []}
        checked = last = 0
        while rows := self._db.execute(
            "SELECT number, key FROM memory_items WHERE tenant = ? AND kind = 'event' "
            "AND number > ? AND number <= ? ORDER BY number LIMIT 500",
            (tenant, last, watermark),
        ).fetchall():
            for last, key in rows:
                verdict = self._compare(tenant, name, backend, last)
                if verdict in found:
                    # An erasure may have come in between.
                    verdict = self._compare(tenant, name, backend, last)
                checked += verdict is not None
                if verdict in found:
                    found[verdict].append(key)
                if verdict == "missing" and repair:
                    with self._own():
                        self._db.execute(
                            "UPDATE memory_deliveries SET state = 'waiting', next_at = 0 "
                            "WHERE number = ? AND backend = ? AND state = 'done'",
                            (last, name),
                        )
        check = Check(watermark, checked, *(tuple(found[kind]) for kind in ("missing", "different", "left_over")))
        with self._own():
            self._db.execute(
                "INSERT INTO memory_checks (tenant, backend, watermark, checked_at, checked, missing, different, left_over) "
                "VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                (tenant, name, watermark, self._clock(), checked, *(len(found[kind]) for kind in found)),
            )
        return check

    def _compare(self, tenant: str, name: str, backend: Backend, number: int) -> str | None:
        """``None`` if there is nothing to compare."""
        event, stored_id, erased = self._db.execute(
            "SELECT i.event, d.stored_id, (SELECT w.state FROM memory_items e JOIN memory_deliveries w "
            "ON w.number = e.number AND w.backend = d.backend WHERE e.tenant = i.tenant AND e.key = i.key "
            "AND e.kind = 'erase') FROM memory_items i LEFT JOIN memory_deliveries d "
            "ON d.number = i.number AND d.backend = ? AND d.state = 'done' WHERE i.number = ?",
            (name, number),
        ).fetchone()
        if stored_id is None or erased in ("waiting", "refused"):
            return None
        stored = backend.fetch(tenant, stored_id)
        if erased is not None:
            return "same" if stored is None else "left_over"
        if stored is None:
            return "missing"
        return "same" if _normal(stored) == json.loads(event) else "different"

    # ----- Reads -----

    def _route(self, tenant: str) -> tuple[int, str | None]:
        row = self._db.execute(
            "SELECT id, backend FROM memory_reads WHERE tenant = ? ORDER BY id DESC LIMIT 1", (tenant,)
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

    def switch_reads(
        self, tenant: str, to: str, *, reason: str, comparisons: int, check_age_seconds: float = 3600.0
    ) -> None:
        """Reads from another backend from now on. Raises :class:`NotReady` unless it has
        everything, a check of that is clean and not old, and at least this many comparisons since
        the last change found nothing that the tenant may not see. Use 0 to go back."""
        with self._own():
            reasons = self._obstacles(tenant, to, comparisons, check_age_seconds)
            if reasons:
                raise NotReady(reasons)
            self._read_from(tenant, to, reason)

    def _obstacles(self, tenant: str, to: str, comparisons: int, check_age: float) -> list[str]:
        route, _ = self._route(tenant)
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
            "SELECT watermark, checked_at, missing + different + left_over FROM memory_checks "
            "WHERE tenant = ? AND backend = ? ORDER BY id DESC LIMIT 1",
            (tenant, to),
        ).fetchone()
        if check is None or check[0] < (history or 0) or self._clock() - check[1] > check_age:
            reasons.append(f"{to} was not reconciled lately")
        elif check[2]:
            reasons.append(f"the last check of {to} found {check[2]} problems")
        made, unauthorized = self._db.execute(
            "SELECT COALESCE(SUM(NOT failed), 0), COALESCE(SUM(unauthorized), 0) FROM memory_comparisons "
            "WHERE tenant = ? AND backend = ? AND route = ?",
            (tenant, to, route),
        ).fetchone()
        if made < comparisons:
            reasons.append(f"only {made} of {comparisons} comparisons were made")
        if unauthorized:
            reasons.append(f"{to} returned {unauthorized} hits that {tenant} may not see")
        return reasons

    def disable(self, tenant: str, backend: str) -> None:
        """Sends nothing more to a backend. **Later erasures do not reach it either, so delete
        what it has of the tenant first.**"""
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
                "UPDATE memory_deliveries SET state = 'skipped', note = 'disabled' "
                "WHERE tenant = ? AND backend = ? AND state IN ('waiting', 'refused')",
                (tenant, backend),
            )
            self._db.execute("DELETE FROM memory_backends WHERE tenant = ? AND backend = ?", (tenant, backend))

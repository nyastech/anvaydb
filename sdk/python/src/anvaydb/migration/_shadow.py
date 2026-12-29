from __future__ import annotations

import queue
import sqlite3
import threading
import time
from collections.abc import Callable, Iterable, Mapping
from typing import Any

from ._backends import Backend, Found
from ._outbox import Outbox


class Shadow:
    """Asks the other backend the same, in the background, and stores how the answers compare.

    The application calls :meth:`compare` after its own recall and goes on at once. Its answer
    never changes. No query and no text is stored. **If the backend that serves the reads
    returned something that the tenant may not see, the tenant's reads stop.**"""

    def __init__(
        self, connect: Callable[[], sqlite3.Connection], backends: Mapping[str, Backend], *, waiting: int = 100
    ) -> None:
        self._connect, self._backends = connect, backends
        self._queue: queue.Queue[tuple[Any, ...] | None] = queue.Queue(waiting)
        #: Comparisons that were left out, since too many were waiting.
        self.dropped = 0
        #: Comparisons that could not be stored.
        self.broken = 0
        self._thread = threading.Thread(target=self._run, daemon=True)
        self._thread.start()

    def compare(
        self, tenant: str, serving: str, other: str, scope: str, query: str,
        found: Found, took_ms: float, *, also_allowed: Iterable[str] = (),
    ) -> None:
        """``found`` is what ``serving`` answered. Hits are expected from ``scope`` and from
        those in ``also_allowed``."""
        allowed = frozenset({scope, *also_allowed})
        asked_at = time.time() - took_ms / 1000
        try:
            self._queue.put_nowait((tenant, serving, other, scope, query, found, took_ms, allowed, asked_at))
        except queue.Full:
            self.dropped += 1

    def close(self) -> None:
        """Returns once all that wait are done."""
        self._queue.put(None)
        self._thread.join()

    def _run(self) -> None:
        connection = self._connect()
        try:
            outbox = Outbox(connection)
            while (job := self._queue.get()) is not None:
                try:
                    self._judge(connection, outbox, *job)
                except Exception:
                    # A problem here must not reach the application.
                    self.broken += 1
        finally:
            connection.close()

    def _judge(
        self, connection: sqlite3.Connection, outbox: Outbox, tenant: str, serving: str, other: str,
        scope: str, query: str, found: Found, took_ms: float, allowed: frozenset[str], asked_at: float,
    ) -> None:
        route, reads_from = outbox._route(tenant)
        mine, wrong, _ = self._keys(connection, tenant, serving, found, allowed, asked_at)
        if wrong and reads_from == serving:
            outbox.stop_reads(tenant, reason=f"{serving} returned {wrong} hits that {tenant} may not see")
        if other not in outbox.backends(tenant):
            return
        failed, answer, asked_at, began = False, Found(()), time.time(), time.monotonic()
        try:
            answer = self._backends[other].recall(tenant, scope, query, max(len(found.hits), 1))
        except Exception:
            failed = True
        other_ms = (time.monotonic() - began) * 1000
        theirs, unauthorized, unknown = self._keys(connection, tenant, other, answer, allowed, asked_at)
        overlap = len(mine & theirs) / len(mine) if mine and not failed else None
        with outbox._own():
            connection.execute(
                "INSERT INTO memory_comparisons (tenant, backend, route, compared_at, failed, overlap, unauthorized, "
                "unknown, serving_ms, other_ms, cost) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                (tenant, other, route, time.time(), failed, overlap, unauthorized, unknown, took_ms, other_ms, answer.cost),
            )

    @staticmethod
    def _keys(
        connection: sqlite3.Connection, tenant: str, name: str, found: Found, allowed: frozenset[str], asked_at: float
    ) -> tuple[set[str], int, int]:
        """The application's keys of the hits, how many the tenant may not see, and how many
        the outbox does not know."""
        keys, wrong, unknown = set(), 0, 0
        for hit in found.hits:
            row = connection.execute(
                "SELECT i.tenant, i.key, EXISTS (SELECT 1 FROM memory_items e JOIN memory_deliveries w "
                "ON w.number = e.number WHERE e.tenant = i.tenant AND e.key = i.key AND e.kind = 'erase' "
                "AND w.backend = d.backend AND w.state = 'done' AND w.settled_at < ?) FROM memory_deliveries d "
                "JOIN memory_items i ON i.number = d.number WHERE d.backend = ? AND d.stored_id = ? "
                # An ID may be the same for two tenants.
                "ORDER BY i.tenant = ? DESC LIMIT 1",
                (asked_at, name, hit.id, tenant),
            ).fetchone()
            if hit.scope not in allowed or (row is not None and (row[0] != tenant or row[2])):
                wrong += 1
            elif row is None:
                unknown += 1
            else:
                keys.add(row[1])
        return keys, wrong, unknown

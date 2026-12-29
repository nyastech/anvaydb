from __future__ import annotations

import queue
import sqlite3
import threading
import time
from collections.abc import Callable, Iterable, Mapping
from dataclasses import dataclass
from typing import Any

from ._backends import Backend, Found
from ._outbox import Outbox


@dataclass(frozen=True)
class _Asked:
    tenant: str
    serving: str
    other: str
    scope: str
    query: str
    limit: int
    found: Found
    asked_at: float
    took_ms: float
    allowed: frozenset[str]


#: This many times as many answers can wait for their check as for a comparison.
_CHECKS = 100


class Shadow:
    """Asks the other backend the same, in the background, and stores how the answers compare.

    The application calls :meth:`compare` after its own recall and goes on at once. Its answer
    never changes. No query and no text is stored. **If the backend that serves the reads
    returned something that the tenant may not see, the tenant's reads stop.**"""

    def __init__(
        self, connect: Callable[[], sqlite3.Connection], backends: Mapping[str, Backend], *, waiting: int = 100
    ) -> None:
        self._connect, self._backends = connect, backends
        # What was served is checked by a thread of its own, however slow the other backend is.
        self._served: queue.Queue[_Asked | None] = queue.Queue(waiting * _CHECKS)
        self._waiting: queue.Queue[_Asked | None] = queue.Queue(waiting)
        #: Served answers that were not even checked. **Watch this: it has to stay 0.** It grows if
        #: the database is far too slow, or if a check failed.
        self.unchecked = 0
        #: Comparisons that were left out, since too many were waiting.
        self.dropped = 0
        #: Failures here, such as without a connection. If a wrong hit cannot be noted, that is tried
        #: until it works, and each time counts.
        self.broken = 0
        self._threads = [
            threading.Thread(target=self._run, args=(self._served, self._check), daemon=True),
            threading.Thread(target=self._run, args=(self._waiting, self._compare), daemon=True),
        ]
        for thread in self._threads:
            thread.start()

    def compare(
        self, tenant: str, serving: str, other: str, scope: str, query: str,
        found: Found, *, limit: int, asked_at: float, took_ms: float, also_allowed: Iterable[str] = (),
    ) -> None:
        """``found`` is what ``serving`` answered to a recall of up to ``limit`` hits that began at
        ``asked_at``, by ``time.time()``. These hits are expected from ``scope`` and from those in ``also_allowed``.
        **The other is asked only for** ``scope``, so all of its hits have to be from there, and
        what was served from other scopes lowers the overlap."""
        allowed = frozenset({scope, *also_allowed})
        try:
            self._served.put_nowait(_Asked(tenant, serving, other, scope, query, limit, found, asked_at, took_ms, allowed))
        except queue.Full:
            self.unchecked += 1

    def close(self, timeout: float = 30.0) -> bool:
        """Waits until all is done, and returns whether it is. Call nothing after it."""
        deadline = time.monotonic() + timeout
        try:
            self._served.put(None, timeout=timeout)
        except queue.Full:
            return False
        for thread in self._threads:
            thread.join(max(0.0, deadline - time.monotonic()))
        return not any(thread.is_alive() for thread in self._threads)

    def _run(self, jobs: queue.Queue[_Asked | None], work: Callable[[sqlite3.Connection, _Asked], None]) -> None:
        connection = None
        while (asked := jobs.get()) is not None:
            try:
                connection = connection or self._connect()
                work(connection, asked)
            except Exception:
                # A problem here must not reach the application.
                self.broken += 1
                self.unchecked += jobs is self._served
        if jobs is self._served:
            self._waiting.put(None)
        if connection is not None:
            connection.close()

    def _check(self, connection: sqlite3.Connection, asked: _Asked) -> None:
        outbox = Outbox(connection)
        wrong = self._keys(connection, asked.tenant, asked.serving, asked.found, asked.allowed, asked.asked_at)[1]
        if wrong:
            self._insist(outbox, lambda: outbox._found_wrong(asked.tenant, asked.serving, wrong))
        try:
            self._waiting.put_nowait(asked)
        except queue.Full:
            self.dropped += 1

    def _insist(self, outbox: Outbox, work: Callable[[], None]) -> None:
        """Until it is written, reads go on from a backend that returned a wrong hit. So this does
        not give up, such as while another connection holds the lock for long."""
        wait = 0.05
        while True:
            try:
                with outbox._own():
                    return work()
            except sqlite3.OperationalError:
                self.broken += 1
                time.sleep(wait)
                wait = min(2 * wait, 5.0)

    def _compare(self, connection: sqlite3.Connection, asked: _Asked) -> None:
        outbox, tenant, other = Outbox(connection), asked.tenant, asked.other
        if other not in outbox.backends(tenant):
            return
        since = outbox._require(tenant, other)
        enabled_at = outbox._one("SELECT enabled_at FROM memory_backends WHERE tenant = ? AND backend = ?", tenant, other)
        if enabled_at is None or enabled_at > asked.asked_at:
            # The tenant had not agreed yet when this was asked.
            return
        route, reads_from, changed_at = outbox._route(tenant)
        if reads_from != asked.serving or changed_at > asked.asked_at:
            # It is from before the last change, so it says nothing about the time since.
            return
        mine, _, lacking = self._keys(connection, tenant, asked.serving, asked.found, asked.allowed, asked.asked_at)
        # Nobody may see the query once it is disabled. What is under way then is covered by the wait
        # that ``disable`` asks for.
        outbox._require(tenant, other, since)
        error, answer, asked_at, began = None, Found(()), time.time(), time.monotonic()
        try:
            answer = self._backends[other].recall(tenant, asked.scope, asked.query, asked.limit)
        except Exception as failure:
            error = type(failure).__name__
        other_ms = (time.monotonic() - began) * 1000
        theirs, unauthorized, unknown = self._keys(connection, tenant, other, answer, frozenset({asked.scope}), asked_at)
        # What the outbox does not know cannot be found in the other, so it counts as not found.
        served = len(mine) + lacking
        overlap = len(mine & theirs) / served if served and error is None else None
        values: tuple[Any, ...] = (
            tenant, other, route, time.time(), error, len(answer.hits), overlap, unauthorized, unknown, lacking,
            asked.took_ms, other_ms, answer.cost,
        )

        def stop() -> None:
            outbox._require(tenant, other, since)
            # The reads may have been switched to it since it was asked.
            outbox._found_wrong(tenant, other, unauthorized)

        # By itself, so that nothing else about the comparison can prevent it.
        if unauthorized:
            self._insist(outbox, stop)
        with outbox._own():
            outbox._require(tenant, other, since)
            connection.execute(
                "INSERT INTO memory_comparisons (tenant, backend, route, compared_at, error, hits, overlap, unauthorized, "
                "unknown, serving_unknown, serving_ms, other_ms, cost) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                values,
            )

    def _keys(
        self, connection: sqlite3.Connection, tenant: str, name: str, found: Found, allowed: frozenset[str], asked_at: float
    ) -> tuple[set[str], int, int]:
        """The application's keys of the hits, how many the tenant may not see, and how many
        the outbox does not know."""
        global_ids = getattr(self._backends[name], "global_ids", False)
        keys, wrong, unknown = set(), 0, 0
        for hit in found.hits:
            row = connection.execute(
                "SELECT i.tenant = :tenant AS own, i.key, i.scope, EXISTS (SELECT 1 FROM memory_items e JOIN memory_deliveries w "
                "ON w.number = e.number WHERE e.tenant = i.tenant AND e.key = i.key AND e.kind = 'erase' "
                "AND w.backend = d.backend AND w.first_done_at < :asked_at) AS erased FROM memory_deliveries d "
                "JOIN memory_items i ON i.number = d.number WHERE d.backend = :backend AND d.number IN "
                "(SELECT number FROM memory_deliveries WHERE backend = :backend AND stored_id = :stored "
                "UNION SELECT number FROM memory_copies WHERE backend = :backend AND stored_id = :stored) "
                "ORDER BY own DESC, erased LIMIT 1",
                {"tenant": tenant, "asked_at": asked_at, "backend": name, "stored": hit.id},
            ).fetchone()
            own, key, scope, erased = row or (False, "", "", False)
            foreign = row is not None and not own and global_ids
            # The backend may name another scope than the one that the event was stored in.
            elsewhere = own and scope not in allowed
            if hit.scope not in allowed or elsewhere or foreign or (own and erased):
                wrong += 1
            elif own:
                keys.add(key)
            else:
                unknown += 1
        return keys, wrong, unknown

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
from typing import Any, Protocol

from .._client import Client
from .._errors import ApiError, NotFound


class Refused(Exception):
    """The backend will never do this. Any other error is tried again.

    ``may_be_stored`` says that something is there under this key, whose ID is not known.
    A later erasure then has to be done by hand."""

    def __init__(self, message: str, *, may_be_stored: bool = False) -> None:
        super().__init__(message)
        self.may_be_stored = may_be_stored


@dataclass(frozen=True)
class Hit:
    """One event that a recall found. ``scope`` is where the backend says it is from."""

    id: str
    scope: str


@dataclass(frozen=True)
class Found:
    hits: tuple[Hit, ...]
    #: What the recall cost, in a unit of your choice.
    cost: float = 0.0


class Backend(Protocol):
    """A memory service. Write one for the service that you leave.

    An event is a ``dict`` with ``scope``, ``text`` or ``data``, ``modality``,
    ``observed_at`` and ``labels``. An ID must never be used for another event later. If IDs
    are different for all tenants too, set ``global_ids = True``: a hit with the ID of another
    tenant's event is then noticed."""

    def store(self, tenant: str, key: str, event: Mapping[str, Any]) -> str:
        """Stores an event and returns its ID there. **It is called again with the same key
        if the first answer was lost, and must not store the event twice then.** If the
        service has no such keys, look for one with the key before you store it."""

    def erase(self, tenant: str, stored_id: str, scope: str) -> None:
        """Returns once the event is gone, also if it was gone before. Raises
        :class:`Refused` if it is there but cannot be erased."""

    def fetch(self, tenant: str, stored_id: str) -> Mapping[str, Any] | None:
        """The event as it is stored, or ``None`` if there is none. Leave nothing out that
        was stored, or it counts as different."""

    def recall(self, tenant: str, scope: str, query: str, limit: int) -> Found:
        """What the service finds, best first."""


#: The same request would get the same answer. A token that is wrong can be replaced, and a
#: server that is busy recovers, so those are tried again.
_FINAL = frozenset({400, 409, 413, 415, 422})
#: Another request has the key, maybe an earlier one of ours with the token of another actor.
_TAKEN = frozenset({"IDEMPOTENCY_KEY_TAKEN", "PAYLOAD_MISMATCH"})
_MOST_HITS = 50


class AnvayBackend:
    """AnvayDB, with one client for each tenant, since a token belongs to one tenant.
    A token needs ``capture``, ``lookup``, ``recall`` and ``erase``."""

    global_ids = True

    def __init__(self, clients: Mapping[str, Client], *, erase_timeout: float = 60.0) -> None:
        self._clients = clients
        self._erase_timeout = erase_timeout

    def store(self, tenant: str, key: str, event: Mapping[str, Any]) -> str:
        content = {"text": event["text"]} if "text" in event else {"data": event["data"]}
        try:
            return (
                self._clients[tenant]
                .capture(
                    event["scope"],
                    **content,
                    modality=event["modality"],
                    observed_at=event["observed_at"],
                    labels=event["labels"],
                    idempotency_key=key,
                )
                .event_id
            )
        except ApiError as error:
            if error.status in _FINAL:
                raise Refused(f"{error.status} {error.code}", may_be_stored=error.code in _TAKEN) from error
            raise
        except (TypeError, ValueError) as error:
            # The client did not even send it.
            raise Refused(type(error).__name__) from error

    def erase(self, tenant: str, stored_id: str, scope: str) -> None:
        client = self._clients[tenant]
        erased = client.erase(scope, [stored_id])
        client.wait_until_erased(erased, timeout=self._erase_timeout)
        # What was erased from this scope before is not in ``not_found``. A lookup cannot tell more,
        # since what the token may not see looks as if it were not there.
        if erased.not_found:
            raise Refused("it is not in this scope: look for it with a token that sees all, erase it, and then skip this")

    def fetch(self, tenant: str, stored_id: str) -> Mapping[str, Any] | None:
        try:
            found = self._clients[tenant].event(stored_id)
        except NotFound:
            return None
        content = found["content"]
        kind = content["kind"]
        return {
            "scope": found["scope"],
            ("text" if kind == "text" else "data"): content["text" if kind == "text" else "data"],
            "modality": found["modality"],
            "observed_at": found["context"]["observed_at"],
            "labels": found["context"]["labels"],
        }

    def recall(self, tenant: str, scope: str, query: str, limit: int) -> Found:
        pack = self._clients[tenant].recall(scope, query, limits={"events": min(limit, _MOST_HITS)})
        return Found(tuple(Hit(event.id, event.scope) for event in pack.events))

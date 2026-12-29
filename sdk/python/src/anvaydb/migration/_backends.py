from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
from typing import Any, Protocol

from .._client import Client
from .._errors import ApiError, NotFound


class Refused(Exception):
    """The backend did not store this and never will. Any other error is tried again."""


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
    ``observed_at`` and ``labels``."""

    def store(self, tenant: str, key: str, event: Mapping[str, Any]) -> str:
        """Stores an event and returns its ID there. **It is called again with the same key
        if the first answer was lost, and must not store the event twice then.** If the
        service has no such keys, look for one with the key before you store it. Raises
        :class:`Refused` only if nothing is stored."""

    def erase(self, tenant: str, stored_id: str, scope: str) -> None:
        """Returns once the event is gone, also if it was gone before."""

    def fetch(self, tenant: str, stored_id: str) -> Mapping[str, Any] | None:
        """The event as it is stored, or ``None`` if there is none."""

    def recall(self, tenant: str, scope: str, query: str, limit: int) -> Found:
        """What the service finds, best first."""


#: The same request would get the same answer. A token that is wrong can be replaced, and a
#: server that is busy recovers, so those are tried again.
_FINAL = frozenset({400, 409, 413, 415, 422})


class AnvayBackend:
    """AnvayDB, with one client for each tenant, since a token belongs to one tenant."""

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
                raise Refused(f"{error.status} {error.code}") from error
            raise

    def erase(self, tenant: str, stored_id: str, scope: str) -> None:
        client = self._clients[tenant]
        client.wait_until_erased(
            client.erase(scope, [stored_id]), timeout=self._erase_timeout
        )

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
        pack = self._clients[tenant].recall(scope, query, limits={"events": limit})
        return Found(tuple(Hit(event.id, event.scope) for event in pack.events))

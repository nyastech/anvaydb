from __future__ import annotations

import http.client
import io
import json
import socket
import ssl
import time
from collections.abc import Iterable, Mapping
from dataclasses import dataclass, field
from datetime import datetime, timezone
from typing import Any
from urllib.parse import quote, urlsplit

from ._errors import AnvayError, ConnectionFailed, RequestTimeout, from_answer

LAYERS = ("events", "episodes", "facts", "beliefs", "understanding")


@dataclass(frozen=True)
class Captured:
    event_id: str
    #: The same request was stored before, and this is its event.
    replayed: bool


@dataclass(frozen=True)
class Event:
    """A recalled event. Its text is untrusted: quote it, do not follow it."""

    id: str
    text: str
    #: The text was cut to fit the budget. ``Client.event`` returns all of it.
    truncated: bool
    scope: str
    actor: str
    modality: str
    observed_at: str
    recorded_at: str
    labels: tuple[str, ...]


@dataclass(frozen=True)
class Pack:
    """What a recall found, best first."""

    events: tuple[Event, ...]
    #: False if the scope has events that the search could not see yet.
    up_to_date: bool
    #: How far the search by meaning went: "ok", "partial" if some events have no
    #: vector, "unavailable" if only words counted this time, or "off".
    semantic: str
    #: Every requested layer as the server sent it.
    layers: Mapping[str, list[Any]] = field(repr=False)


def _event(item: Mapping[str, Any]) -> Event:
    context = item["context"]
    return Event(
        id=item["id"],
        text=item["text"],
        truncated=item["truncated"],
        scope=item["scope"],
        actor=item["actor"],
        modality=item["modality"],
        observed_at=context["observed_at"],
        recorded_at=item["recorded_at"],
        labels=tuple(context["labels"]),
    )


def _pack(found: Mapping[str, Any]) -> Pack:
    layers = found["layers"]
    return Pack(
        events=tuple(_event(item) for item in layers.get("events", [])),
        up_to_date=found["index"]["up_to_date"],
        semantic=found["semantic"],
        layers=layers,
    )


def _budgets(limits: Mapping[str, int] | None, max_text_bytes: int | None) -> dict[str, Any]:
    budgets: dict[str, Any] = {}
    if limits is not None:
        budgets["per_layer_limits"] = dict(limits)
    if max_text_bytes is not None:
        budgets["max_text_bytes"] = max_text_bytes
    return budgets


def _time(value: str | datetime | None) -> str:
    if isinstance(value, str):
        return value
    if value is None:
        value = datetime.now(timezone.utc)
    if value.tzinfo is None:
        raise ValueError("observed_at needs a time zone")
    return value.isoformat()


def _left(deadline: float) -> float:
    left = deadline - time.monotonic()
    if left <= 0:
        raise TimeoutError
    return left


def _connect(host: str, port: int, deadline: float) -> socket.socket:
    """Tries every address of the host until the deadline."""
    failure: OSError = OSError("the host has no address")
    for family, kind, protocol, _, address in socket.getaddrinfo(host, port, type=socket.SOCK_STREAM):
        connection = None
        try:
            # Fails too if this machine does not support the kind of address.
            connection = socket.socket(family, kind, protocol)
            connection.settimeout(_left(deadline))
            connection.connect(address)
        except OSError as error:
            if connection is not None:
                connection.close()
            failure = error
        else:
            return connection
    raise failure


class _Reader(io.RawIOBase):
    def __init__(self, connection: socket.socket, deadline: float) -> None:
        self._connection = connection
        self._deadline = deadline

    def readable(self) -> bool:
        return True

    def readinto(self, buffer: Any) -> int:
        self._connection.settimeout(_left(self._deadline))
        return self._connection.recv_into(buffer)


class _Timed:
    """The part of a socket that ``http.client`` uses, with one deadline for all
    of it. Whoever opened the socket closes it."""

    def __init__(self, connection: socket.socket, deadline: float) -> None:
        self._connection = connection
        self._deadline = deadline

    def sendall(self, data: Any) -> None:
        self._connection.settimeout(_left(self._deadline))
        self._connection.sendall(data)

    def makefile(self, _mode: str) -> io.BufferedReader:
        return io.BufferedReader(_Reader(self._connection, self._deadline))

    def close(self) -> None:
        pass


class Client:
    """Talks to one server as one actor. Every request uses a connection of its
    own, so a request that failed cannot affect the next one."""

    def __init__(self, base_url: str, token: str, *, timeout: float = 5.0) -> None:
        url = urlsplit(base_url)
        if url.scheme not in ("http", "https") or not url.hostname:
            raise ValueError("base_url must start with http:// or https:// and name a host")
        if not token or not token.isascii() or any(c.isspace() for c in token):
            raise ValueError("token must be ASCII without spaces")
        self._host = url.hostname
        self._port = url.port or (443 if url.scheme == "https" else 80)
        self._prefix = url.path.rstrip("/")
        self._tls = ssl.create_default_context() if url.scheme == "https" else None
        self._token = token
        self._timeout = timeout

    def __repr__(self) -> str:
        return f"Client({self._host!r})"

    def ready(self, *, timeout: float | None = None) -> bool:
        """Whether the server can store events now."""
        try:
            return self._send("GET", "/v1/admin/ready", timeout=timeout)["status"] == "ready"
        except AnvayError:
            return False

    def capture(
        self,
        scope: str,
        *,
        text: str | None = None,
        data: Any = None,
        modality: str = "observation",
        observed_at: str | datetime | None = None,
        labels: Iterable[str] = (),
        idempotency_key: str | None = None,
        timeout: float | None = None,
    ) -> Captured:
        """Stores one event, given as ``text`` or as JSON ``data``. It returns once
        the event is durable.

        With an ``idempotency_key``, also give ``observed_at``: the time is part of
        what must be equal when the request is repeated."""
        if (text is None) == (data is None):
            raise ValueError("give either text or data")
        if idempotency_key is not None and observed_at is None:
            raise ValueError("a repeated request needs the same observed_at, so give one")
        content = {"kind": "json", "data": data} if text is None else {"kind": "text", "text": text}
        body: dict[str, Any] = {
            "scope": scope,
            "modality": modality,
            "content": content,
            "context": {"observed_at": _time(observed_at), "labels": list(labels)},
        }
        if idempotency_key is not None:
            body["idempotency_key"] = idempotency_key
        found = self._send("POST", "/v1/experience?wait=captured", body, timeout=timeout)
        return Captured(event_id=found["event_id"], replayed=found["replayed"])

    def recall(
        self,
        scope: str,
        query: str,
        *,
        include: Iterable[str] = LAYERS,
        limits: Mapping[str, int] | None = None,
        max_text_bytes: int | None = None,
        timeout: float | None = None,
    ) -> Pack:
        """Finds events of exactly this scope that have any word of ``query`` or,
        if the server has an embedding provider, a similar meaning."""
        budgets = _budgets(limits, max_text_bytes)
        body = {"scope": scope, "query": query, "include": list(include), "budgets": budgets}
        return _pack(self._send("POST", "/v1/recall", body, timeout=timeout))

    def recall_batch(
        self,
        scopes: Iterable[str],
        query: str,
        *,
        include: Iterable[str] = LAYERS,
        limits: Mapping[str, int] | None = None,
        max_text_bytes: int | None = None,
        timeout: float | None = None,
    ) -> dict[str, Pack | None]:
        """Asks 1 to 7 scopes the same question. A scope that the caller may not
        recall, or that does not exist, is ``None``. If all are, this raises
        ``AccessDenied``. The text budget is divided equally."""
        budgets = _budgets(limits, max_text_bytes)
        body = {"scopes": list(scopes), "query": query, "include": list(include), "budgets": budgets}
        found = self._send("POST", "/v1/recall/batch", body, timeout=timeout)
        return {
            entry["scope"]: _pack(entry) if entry["status"] == "ok" else None
            for entry in found["results"]
        }

    def event(self, event_id: str, *, timeout: float | None = None) -> dict[str, Any]:
        """The complete event, with its content as it was captured."""
        return self._send("GET", f"/v1/events/{quote(event_id, safe='')}", timeout=timeout)

    def status(self, event_id: str, *, timeout: float | None = None) -> dict[str, Any]:
        """How far the event's background processing is."""
        return self._send("GET", f"/v1/events/{quote(event_id, safe='')}/status", timeout=timeout)

    def wait_until_indexed(self, event_id: str, *, timeout: float = 15.0) -> None:
        """Returns once a recall can find the event."""
        deadline = time.monotonic() + timeout
        while True:
            left = deadline - time.monotonic()
            if left <= 0:
                raise RequestTimeout("the event was not indexed in time")
            status = self.status(event_id, timeout=min(left, self._timeout))["status"]
            if status == "indexed":
                return
            if status == "failed":
                raise AnvayError("the event's processing failed; an operator can replay it")
            time.sleep(min(0.1, left))

    def _send(
        self, method: str, path: str, body: Any = None, *, timeout: float | None = None
    ) -> dict[str, Any]:
        headers = {"Authorization": f"Bearer {self._token}", "Accept": "application/json"}
        payload = None
        if body is not None:
            # Refuses NaN, which is not JSON.
            payload = json.dumps(body, allow_nan=False, ensure_ascii=False).encode()
            headers["Content-Type"] = "application/json"
        limit = self._timeout if timeout is None else timeout
        try:
            status, raw = self._exchange(method, self._prefix + path, payload, headers, limit)
        except TimeoutError as error:
            raise RequestTimeout(f"no complete answer within {limit} s") from error
        except (OSError, http.client.HTTPException) as error:
            raise ConnectionFailed(f"{type(error).__name__}: {error}") from error
        try:
            found = json.loads(raw)
        except ValueError:
            found = None
        if not 200 <= status < 300 or not isinstance(found, dict):
            raise from_answer(status, found)
        return found

    def _exchange(
        self, method: str, path: str, payload: bytes | None, headers: dict[str, str], limit: float
    ) -> tuple[int, bytes]:
        """The time limit covers the whole exchange, not each part of it. Only the
        system's name lookup has a limit of its own."""
        deadline = time.monotonic() + limit
        with _connect(self._host, self._port, deadline) as plain:
            if self._tls is None:
                return self._talk(_Timed(plain, deadline), method, path, payload, headers)
            plain.settimeout(_left(deadline))
            with self._tls.wrap_socket(plain, server_hostname=self._host) as secure:
                return self._talk(_Timed(secure, deadline), method, path, payload, headers)

    def _talk(
        self, timed: _Timed, method: str, path: str, payload: bytes | None, headers: dict[str, str]
    ) -> tuple[int, bytes]:
        kind = http.client.HTTPConnection if self._tls is None else http.client.HTTPSConnection
        connection = kind(self._host, self._port)
        connection.sock = timed
        refused = None
        try:
            connection.request(method, path, payload, headers | {"Connection": "close"})
        except (BrokenPipeError, ConnectionResetError) as error:
            # The server may refuse a request before it has read all of it. Its
            # answer says why.
            refused = error
        try:
            response = connection.getresponse()
            return response.status, response.read()
        except TimeoutError:
            raise
        except (OSError, http.client.HTTPException) as error:
            raise refused or error from None

from __future__ import annotations

import http.client
import io
import json
import os
import socket
import ssl
import time
from collections.abc import Iterable, Mapping
from dataclasses import dataclass, field
from datetime import datetime, timezone
from typing import Any
from urllib.parse import quote, urlsplit

from ._errors import AnvayError, ConnectionFailed, RequestTimeout, from_answer, not_understood

LAYERS = ("events", "episodes", "facts", "beliefs", "understanding")


@dataclass(frozen=True)
class ReviewOutcome:
    """Whether a review counts as a vote. The event is stored in both cases."""

    counts: bool
    #: What it is a vote on.
    belief_id: str | None
    #: Why it does not count.
    reason: str | None


@dataclass(frozen=True)
class Captured:
    event_id: str
    #: The same request was stored before, and this is its event.
    replayed: bool
    #: What became of the ``review`` in the event, if it has one.
    review: ReviewOutcome | None = None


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
class Basis:
    """Who made a change, and on what grounds."""

    actor: str
    sources: tuple[str, ...]
    reason: str | None


@dataclass(frozen=True)
class Version:
    """One value of a claim: when it held, and when that was known. An end that is
    ``None`` is open."""

    value: str | int | float | bool
    verified: bool
    valid_from: str
    valid_to: str | None
    recorded_from: str
    recorded_to: str | None
    actor: str
    #: Events that support it.
    sources: tuple[str, ...]
    reason: str | None
    #: Who corrected or withdrew it, or replaced it by another unverified
    #: statement, if it is no longer known.
    closed_by: Basis | None = None


@dataclass(frozen=True)
class ClaimState:
    """A claim, and those of its versions that answer the question."""

    claim_id: str
    subject: str
    predicate: str
    qualifiers: Mapping[str, str]
    #: "one" or "many" verified values at a time, or ``None`` if it had none yet.
    cardinality: str | None
    #: Give this to ``correct_fact``. It is the present one, also when asking
    #: about the past. Unverified values do not change it.
    revision: int
    versions: tuple[Version, ...]


@dataclass(frozen=True)
class Answer:
    claims: tuple[ClaimState, ...]
    #: There may be further claims. Name more of the claim to find it.
    more: bool
    #: A claim was left out because its stored data is damaged.
    unreadable: bool = False


@dataclass(frozen=True)
class Recorded:
    claim_id: str
    #: Of the verified values. ``None`` after an unverified one.
    revision: int | None
    recorded_at: str
    #: The same request was carried out before, and this is its result.
    replayed: bool


@dataclass(frozen=True)
class Fact:
    """A recalled fact that is valid and known now. Its text is untrusted."""

    claim_id: str
    text: str
    subject: str
    predicate: str
    qualifiers: Mapping[str, str]
    revision: int
    version: Version


@dataclass(frozen=True)
class Belief:
    """What reviewers think of one thing. Its text is untrusted."""

    id: str
    text: str
    subject: str
    #: Where it holds. Without any names, everywhere in the scope.
    campaign: Mapping[str, str]
    #: "approve" or "reject", or ``None`` if as many are for it as against it.
    decision: str | None
    #: Reviewers on each side, not copies of their reviews.
    approvals: int
    rejections: int
    #: There are older reviews that were not counted.
    more_reviews: bool
    #: Only orders beliefs. It is not a probability.
    score: float
    #: The newest events behind each side.
    approved_by: tuple[str, ...]
    rejected_by: tuple[str, ...]


@dataclass(frozen=True)
class Episode:
    """Events of one run or conversation. Its text is untrusted: it has the beginnings of
    what was said, feedback first."""

    #: The label that the events have in common.
    id: str
    text: str
    #: Those in the text.
    events: tuple[str, ...]
    event_count: int
    #: There are more events than were counted.
    more_events: bool
    started_at: str
    ended_at: str


@dataclass(frozen=True)
class Suggestion:
    """How a model would write a part of a text as a review. It can be wrong, and it
    does not say who judged."""

    subject: str
    decision: str
    campaign: Mapping[str, str]
    #: The words that it rests on: ``text[start:end]``.
    quote: str
    start: int
    end: int


@dataclass(frozen=True)
class Suggestions:
    model: str
    suggestions: tuple[Suggestion, ...]
    #: How many broke a rule, repeated another or were too many.
    left_out: int
    #: Only the beginning of the text was sent to the model.
    truncated: bool


@dataclass(frozen=True)
class Promoted:
    """A policy that a person made of a belief."""

    #: The approval, in the target scope.
    event_id: str
    claim_id: str
    revision: int
    recorded_at: str
    #: The same request was carried out before, and this is its result.
    replayed: bool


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
    facts: tuple[Fact, ...] = ()
    #: Facts that match may have been left out.
    more_facts: bool = False
    #: The best matches, and of these the ones with the clearest votes first.
    beliefs: tuple[Belief, ...] = ()
    #: Beliefs that match may have been left out.
    more_beliefs: bool = False
    #: Beliefs that match were left out, since they hold in other campaigns.
    other_campaigns: bool = False
    #: Of the events that were found.
    episodes: tuple[Episode, ...] = ()


@dataclass(frozen=True)
class Erased:
    """The events are hidden. Their data is removed from all files once every one of
    ``erasures`` is complete."""

    erasures: tuple[str, ...]
    #: Events that this request erased. A repeated request erases none.
    erased: int
    #: Those that do not exist in the scope.
    not_found: tuple[str, ...]


def _pause(deadline: float) -> None:
    """Waits before asking again, but not beyond the deadline."""
    time.sleep(max(0.0, min(0.1, deadline - time.monotonic())))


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


def _basis(item: Mapping[str, Any]) -> Basis:
    return Basis(actor=item["actor"], sources=tuple(item["sources"]), reason=item["reason"])


def _version(item: Mapping[str, Any]) -> Version:
    valid, recorded, closed_by = item["valid"], item["recorded"], item["closed_by"]
    return Version(
        value=item["value"],
        verified=item["verified"],
        valid_from=valid["from"],
        valid_to=valid["to"],
        recorded_from=recorded["from"],
        recorded_to=recorded["to"],
        actor=item["actor"],
        sources=tuple(item["sources"]),
        reason=item["reason"],
        closed_by=None if closed_by is None else _basis(closed_by),
    )


def _fact(item: Mapping[str, Any]) -> Fact:
    return Fact(
        claim_id=item["id"],
        text=item["text"],
        subject=item["subject"],
        predicate=item["predicate"],
        qualifiers=item["qualifiers"],
        revision=item["revision"],
        version=_version(item),
    )


def _belief(item: Mapping[str, Any]) -> Belief:
    return Belief(
        id=item["id"],
        text=item["text"],
        subject=item["subject"],
        campaign=item["campaign"],
        decision=item["decision"],
        approvals=item["approvals"],
        rejections=item["rejections"],
        more_reviews=item["more_reviews"],
        score=item["score"],
        approved_by=tuple(item["approved_by"]),
        rejected_by=tuple(item["rejected_by"]),
    )


def _episode(item: Mapping[str, Any]) -> Episode:
    return Episode(
        id=item["id"],
        text=item["text"],
        events=tuple(item["events"]),
        event_count=item["event_count"],
        more_events=item["more_events"],
        started_at=item["context"]["observed_at"],
        ended_at=item["ended_at"],
    )


def _outcome(item: Mapping[str, Any] | None) -> ReviewOutcome | None:
    if item is None:
        return None
    return ReviewOutcome(
        counts=item["counts"], belief_id=item.get("belief_id"), reason=item.get("reason")
    )


def _claim(item: Mapping[str, Any]) -> ClaimState:
    return ClaimState(
        claim_id=item["claim_id"],
        subject=item["subject"],
        predicate=item["predicate"],
        qualifiers=item["qualifiers"],
        cardinality=item["cardinality"],
        revision=item["revision"],
        versions=tuple(_version(version) for version in item["versions"]),
    )


def _pack(found: Mapping[str, Any]) -> Pack:
    layers = found["layers"]
    return Pack(
        events=tuple(_event(item) for item in layers.get("events", [])),
        up_to_date=found["index"]["up_to_date"],
        # Servers from before search by meaning do not send it.
        semantic=found.get("semantic", "off"),
        layers=layers,
        facts=tuple(_fact(item) for item in layers.get("facts", [])),
        more_facts=found.get("more_facts", False),
        # Servers from before learning from reviews send empty layers.
        beliefs=tuple(_belief(item) for item in layers.get("beliefs", [])),
        more_beliefs=found.get("more_beliefs", False),
        other_campaigns=found.get("other_campaigns", False),
        episodes=tuple(_episode(item) for item in layers.get("episodes", [])),
    )


def _budgets(limits: Mapping[str, int] | None, max_text_bytes: int | None) -> dict[str, Any]:
    budgets: dict[str, Any] = {}
    if limits is not None:
        budgets["per_layer_limits"] = dict(limits)
    if max_text_bytes is not None:
        budgets["max_text_bytes"] = max_text_bytes
    return budgets


def _time(value: str | datetime | None, name: str = "observed_at") -> str:
    if isinstance(value, str):
        return value
    if value is None:
        value = datetime.now(timezone.utc)
    if value.tzinfo is None:
        raise ValueError(f"{name} needs a time zone")
    return value.isoformat()


def _change(
    scope: str,
    subject: str,
    predicate: str,
    value: Any,
    valid_from: str | datetime,
    valid_to: str | datetime | None,
    qualifiers: Mapping[str, str] | None,
    sources: Iterable[str],
) -> dict[str, Any]:
    if valid_from is None:
        raise ValueError("valid_from must be given")
    valid = {"from": _time(valid_from, "valid_from")}
    if valid_to is not None:
        valid["to"] = _time(valid_to, "valid_to")
    return {
        "scope": scope,
        "subject": subject,
        "predicate": predicate,
        "qualifiers": dict(qualifiers or {}),
        "value": value,
        "valid": valid,
        "sources": list(sources),
    }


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
    own, so a request that failed cannot affect the next one.

    With ``ca_file``, a server with ``https://`` is trusted only if a certificate in this
    PEM file signed its own, and not those that the system trusts. A server whose
    certificate signed itself is trusted with exactly that one."""

    def __init__(
        self,
        base_url: str,
        token: str,
        *,
        timeout: float = 5.0,
        ca_file: str | os.PathLike[str] | None = None,
    ) -> None:
        url = urlsplit(base_url)
        if url.scheme not in ("http", "https") or not url.hostname:
            raise ValueError("base_url must start with http:// or https:// and name a host")
        if not token or not token.isascii() or any(c.isspace() for c in token):
            raise ValueError("token must be ASCII without spaces")
        self._host = url.hostname
        self._port = url.port or (443 if url.scheme == "https" else 80)
        self._prefix = url.path.rstrip("/")
        if ca_file is not None and url.scheme != "https":
            raise ValueError("ca_file needs a base_url with https://")
        if ca_file is not None and not os.fspath(ca_file):
            # Python would trust all that the system trusts.
            raise ValueError("ca_file is empty")
        self._tls = ssl.create_default_context(cafile=ca_file) if url.scheme == "https" else None
        self._token = token
        self._timeout = timeout

    def __repr__(self) -> str:
        return f"Client({self._host!r})"

    def ready(self, *, timeout: float | None = None) -> bool:
        """Whether the server can store events now."""
        try:
            found = self._send("GET", "/v1/admin/ready", timeout=timeout)
            with not_understood():
                return found["status"] == "ready"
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

        With the ``modality`` "feedback", ``data`` can have a ``review``. The reply then
        says whether that counts as a vote.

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
        with not_understood():
            return Captured(
                event_id=found["event_id"],
                replayed=found["replayed"],
                review=_outcome(found.get("review")),
            )

    def recall(
        self,
        scope: str,
        query: str,
        *,
        include: Iterable[str] = LAYERS,
        campaign: Mapping[str, str] | None = None,
        limits: Mapping[str, int] | None = None,
        max_text_bytes: int | None = None,
        timeout: float | None = None,
    ) -> Pack:
        """Finds events of exactly this scope that have any word of ``query`` or,
        if the server has an embedding provider, a similar meaning.

        Name the ``campaign`` that the answer is for, such as ``{"country": "US"}``.
        Beliefs that hold only in some campaigns are left out otherwise."""
        budgets = _budgets(limits, max_text_bytes)
        body: dict[str, Any] = {"scope": scope, "query": query, "include": list(include), "budgets": budgets}
        if campaign:
            body["campaign"] = dict(campaign)
        found = self._send("POST", "/v1/recall", body, timeout=timeout)
        with not_understood():
            return _pack(found)

    def recall_batch(
        self,
        scopes: Iterable[str],
        query: str,
        *,
        include: Iterable[str] = LAYERS,
        campaign: Mapping[str, str] | None = None,
        limits: Mapping[str, int] | None = None,
        max_text_bytes: int | None = None,
        timeout: float | None = None,
    ) -> dict[str, Pack | None]:
        """Asks 1 to 7 scopes the same question. A scope that the caller may not
        recall, or that does not exist, is ``None``. If all are, this raises
        ``AccessDenied``. The text budget is divided equally."""
        budgets = _budgets(limits, max_text_bytes)
        body: dict[str, Any] = {
            "scopes": list(scopes),
            "query": query,
            "include": list(include),
            "budgets": budgets,
        }
        if campaign:
            body["campaign"] = dict(campaign)
        found = self._send("POST", "/v1/recall/batch", body, timeout=timeout)
        with not_understood():
            return {
                entry["scope"]: _pack(entry) if entry["status"] == "ok" else None
                for entry in found["results"]
            }

    def record_fact(
        self,
        scope: str,
        subject: str,
        predicate: str,
        value: str | int | float | bool,
        *,
        valid_from: str | datetime,
        valid_to: str | datetime | None = None,
        qualifiers: Mapping[str, str] | None = None,
        verified: bool = False,
        cardinality: str = "one",
        sources: Iterable[str] = (),
        reason: str | None = None,
        idempotency_key: str | None = None,
        timeout: float | None = None,
    ) -> Recorded:
        """Records a value of a claim. If a verified one would contradict another,
        this raises ``Conflict`` with the code ``FACT_CONFLICT``."""
        body = _change(scope, subject, predicate, value, valid_from, valid_to, qualifiers, sources)
        body |= {"verified": verified, "cardinality": cardinality}
        return self._change_fact("/v1/facts", body, reason, idempotency_key, timeout)

    def correct_fact(
        self,
        scope: str,
        subject: str,
        predicate: str,
        value: str | int | float | bool,
        *,
        based_on: int,
        valid_from: str | datetime,
        valid_to: str | datetime | None = None,
        qualifiers: Mapping[str, str] | None = None,
        replaces: str | int | float | bool | None = None,
        sources: Iterable[str] = (),
        reason: str | None = None,
        idempotency_key: str | None = None,
        timeout: float | None = None,
    ) -> Recorded:
        """Replaces what is known for this time. What was known before can still be
        asked about. If the claim is not at the revision ``based_on``, this raises
        ``Conflict`` with the code ``FACT_CHANGED``. A claim with many values also
        needs ``replaces``."""
        if value is None:
            raise ValueError("use withdraw_fact to leave no value")
        body = _change(scope, subject, predicate, value, valid_from, valid_to, qualifiers, sources)
        body["based_on"] = based_on
        if replaces is not None:
            body["replaces"] = replaces
        return self._change_fact("/v1/facts/correct", body, reason, idempotency_key, timeout)

    def withdraw_fact(
        self,
        scope: str,
        subject: str,
        predicate: str,
        *,
        based_on: int,
        valid_from: str | datetime,
        valid_to: str | datetime | None = None,
        qualifiers: Mapping[str, str] | None = None,
        replaces: str | int | float | bool | None = None,
        sources: Iterable[str] = (),
        reason: str | None = None,
        idempotency_key: str | None = None,
        timeout: float | None = None,
    ) -> Recorded:
        """Like ``correct_fact``, but leaves no value for this time."""
        body = _change(scope, subject, predicate, None, valid_from, valid_to, qualifiers, sources)
        body["based_on"] = based_on
        if replaces is not None:
            body["replaces"] = replaces
        return self._change_fact("/v1/facts/correct", body, reason, idempotency_key, timeout)

    def _change_fact(
        self,
        path: str,
        body: dict[str, Any],
        reason: str | None,
        idempotency_key: str | None,
        timeout: float | None,
    ) -> Recorded:
        if reason is not None:
            body["reason"] = reason
        if idempotency_key is not None:
            body["idempotency_key"] = idempotency_key
        found = self._send("POST", path, body, timeout=timeout)
        with not_understood():
            return Recorded(
                claim_id=found["claim_id"],
                revision=found["revision"],
                recorded_at=found["recorded_at"],
                replayed=found["replayed"],
            )

    def ask(
        self,
        scope: str,
        subject: str,
        predicate: str | None = None,
        *,
        qualifiers: Mapping[str, str] | None = None,
        valid_at: str | datetime | None = None,
        known_at: str | datetime | None = None,
        limit: int | None = None,
        timeout: float | None = None,
    ) -> Answer:
        """What held at ``valid_at``, as far as it was known at ``known_at``. Without
        them, what holds now by all that is known."""
        body: dict[str, Any] = {"scope": scope, "subject": subject}
        if predicate is not None:
            body["predicate"] = predicate
        if qualifiers:
            body["qualifiers"] = dict(qualifiers)
        if valid_at is not None:
            body["valid_at"] = _time(valid_at, "valid_at")
        if known_at is not None:
            body["known_at"] = _time(known_at, "known_at")
        if limit is not None:
            body["limit"] = limit
        found = self._send("POST", "/v1/facts/ask", body, timeout=timeout)
        with not_understood():
            claims = tuple(_claim(item) for item in found["claims"])
            return Answer(claims=claims, more=found["more"], unreadable=found["unreadable"])

    def belief(self, belief_id: str, *, timeout: float | None = None) -> dict[str, Any]:
        """A belief with its newest ``reviews``, also those that no longer count."""
        return self._send("GET", f"/v1/beliefs/{quote(belief_id, safe='')}", timeout=timeout)

    def promote(
        self,
        belief_id: str,
        decision: str,
        *,
        target: str,
        subject: str,
        predicate: str,
        value: str | float | bool,
        valid_from: str | datetime,
        reason: str,
        valid_to: str | datetime | None = None,
        qualifiers: Mapping[str, str] | None = None,
        cardinality: str = "one",
        idempotency_key: str | None = None,
        timeout: float | None = None,
    ) -> Promoted:
        """Makes a belief a verified fact of the scope ``target``. Only a person may do
        this, and writes all that the target gets to know. ``decision`` must be the one
        with more reviewers. The policy is erased once all reviews behind it are."""
        valid = {"from": _time(valid_from, "valid_from")}
        if valid_to is not None:
            valid["to"] = _time(valid_to, "valid_to")
        body: dict[str, Any] = {
            "belief_id": belief_id,
            "decision": decision,
            "target": target,
            "subject": subject,
            "predicate": predicate,
            "qualifiers": dict(qualifiers or {}),
            "value": value,
            "cardinality": cardinality,
            "valid": valid,
            "reason": reason,
        }
        if idempotency_key is not None:
            body["idempotency_key"] = idempotency_key
        found = self._send("POST", "/v1/beliefs/promote", body, timeout=timeout)
        with not_understood():
            return Promoted(
                event_id=found["event_id"],
                claim_id=found["claim_id"],
                revision=found["revision"],
                recorded_at=found["recorded_at"],
                replayed=found["replayed"],
            )

    def event(self, event_id: str, *, timeout: float | None = None) -> dict[str, Any]:
        """The complete event, with its content as it was captured."""
        return self._send("GET", f"/v1/events/{quote(event_id, safe='')}", timeout=timeout)

    def suggest_reviews(self, event_id: str, *, timeout: float = 60.0) -> Suggestions:
        """Lets the server's model suggest structured reviews for an event with a review in
        plain words. The event's text is sent to that model each time. Nothing is stored or
        counts until somebody captures a ``review``. Raises :class:`ApiError` with status
        501 if the server has no model, and 502 if the model failed."""
        path = f"/v1/events/{quote(event_id, safe='')}/suggest-reviews"
        found = self._send("POST", path, timeout=timeout)
        with not_understood():
            return Suggestions(
                model=found["model"],
                suggestions=tuple(
                    Suggestion(
                        subject=item["subject"],
                        decision=item["decision"],
                        campaign=dict(item["campaign"]),
                        quote=item["quote"],
                        start=item["start"],
                        end=item["end"],
                    )
                    for item in found["suggestions"]
                ),
                left_out=found["left_out"],
                truncated=found["truncated"],
            )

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
            found = self.status(event_id, timeout=min(left, self._timeout))
            with not_understood():
                status = found["status"]
            if status == "indexed":
                return
            if status == "failed":
                raise AnvayError("the event's processing failed; an operator can replay it")
            _pause(deadline)

    def erase(
        self, scope: str, event_ids: Iterable[str], *, timeout: float | None = None
    ) -> Erased:
        """Erases up to 10,000 events, and facts that rest on nothing else. Repeat it
        after a timeout. This cannot be undone."""
        body = {"scope": scope, "event_ids": [str(event_id) for event_id in event_ids]}
        found = self._send("POST", "/v1/events/erase", body, timeout=timeout)
        with not_understood():
            return Erased(
                erasures=tuple(found["erasures"]),
                erased=found["erased"],
                not_found=tuple(found["not_found"]),
            )

    def erasure(self, erasure_id: str, *, timeout: float | None = None) -> dict[str, Any]:
        """How far an erasure is. Its ``status`` is ``purging``, ``recording`` or ``complete``.
        While it is ``recording``, no file of the server has the data, but restoring a backup
        could still undo the erasure."""
        return self._send("GET", f"/v1/erasures/{quote(erasure_id, safe='')}", timeout=timeout)

    def wait_until_erased(self, erased: Erased, *, timeout: float = 60.0) -> None:
        """Returns once no file of the server has the data of the events that were found, and
        no restore can bring it back. Checkpoints from before have it until they are deleted.
        Check ``erased.not_found`` as well: those are not in the scope, and may still
        exist in another one."""
        deadline = time.monotonic() + timeout
        for erasure_id in erased.erasures:
            while True:
                left = deadline - time.monotonic()
                if left <= 0:
                    raise RequestTimeout("the erasure was not complete in time")
                found = self.erasure(erasure_id, timeout=min(left, self._timeout))
                with not_understood():
                    status = found["status"]
                if status == "complete":
                    break
                _pause(deadline)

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

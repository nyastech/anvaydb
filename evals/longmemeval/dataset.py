"""Reads a LongMemEval file, and splits it into what the system may see and the key.

Everything is checked before anything is sent anywhere, since a run costs money."""

import hashlib
import json
import random
import re
from dataclasses import dataclass
from datetime import datetime, timedelta, timezone
from pathlib import Path

TYPES = (
    "single-session-user", "single-session-assistant", "single-session-preference",
    "multi-session", "temporal-reasoning", "knowledge-update",
)
FIELDS = (
    "question_id", "question_type", "question", "answer", "question_date", "haystack_session_ids",
    "haystack_dates", "haystack_sessions", "answer_session_ids",
)


class Unusable(ValueError):
    """The file is not what the harness was written for."""


@dataclass(frozen=True)
class Session:
    #: Random, since the original names tell which sessions have the evidence.
    label: str
    turns: tuple[tuple[datetime, str, str], ...]


@dataclass(frozen=True)
class History:
    """All that the system and the reader may know of a question."""

    alias: str
    question: str
    asked_at: datetime
    sessions: tuple[Session, ...]


@dataclass(frozen=True)
class Key:
    """What only the judge and the report may know."""

    question_id: str
    kind: str
    question: str
    answer: str
    evidence: frozenset[str]

    @property
    def has_no_answer(self) -> bool:
        return "_abs" in self.question_id


def parse_time(text: str) -> datetime:
    """Such as `2023/05/20 (Sat) 02:21`. The file names no time zone, so all are taken as UTC."""
    if not (match := re.fullmatch(r"(\d{4}/\d\d/\d\d) (?:\([A-Za-z]{3}\) )?(\d\d:\d\d)", str(text))):
        raise Unusable(f"unusable time: {text!r}")
    try:
        return datetime.strptime(" ".join(match.groups()), "%Y/%m/%d %H:%M").replace(tzinfo=timezone.utc)
    except ValueError as error:
        raise Unusable(f"unusable time: {text!r}") from error


def _turns(at: datetime, turns: list) -> tuple[tuple[datetime, str, str], ...]:
    found = []
    for number, turn in enumerate(turns):
        role, content = turn.get("role"), turn.get("content")
        if role not in ("user", "assistant") or not isinstance(content, str):
            raise Unusable(f"unusable turn: {str(turn)[:200]}")
        # There is nothing to store in an empty one. A second apart keeps their order.
        if content.strip():
            found.append((at + timedelta(seconds=number), role, content))
    return tuple(found)


def _split(item: dict, names: random.Random) -> tuple[History, Key]:
    if missing := [field for field in FIELDS if field not in item]:
        raise Unusable(f"missing: {missing}")
    ids, dates, sessions = (item[f"haystack_{name}"] for name in ("session_ids", "dates", "sessions"))
    if not ids or not len(ids) == len(dates) == len(sessions):
        raise Unusable(f"{len(ids)} sessions with {len(dates)} dates and {len(sessions)} texts")
    if item["question_type"] not in TYPES:
        raise Unusable(f"unknown question type: {item['question_type']!r}")
    question, answer = item["question"], item["answer"]
    # Some answers are numbers.
    if not isinstance(question, str) or type(answer) not in (str, int, float) or not isinstance(item["question_id"], str):
        raise Unusable("the question, its answer or its ID is no text")
    if not question.strip() or not str(answer).strip():
        raise Unusable("the question or its answer is empty")
    contents: dict[str, list] = {}
    for name, turns in zip(ids, sessions, strict=True):
        if contents.setdefault(name, turns) != turns:
            raise Unusable(f"two different sessions are named {name!r}")
    evidence = set(item["answer_session_ids"])
    key = Key(item["question_id"], item["question_type"], question, str(answer), frozenset())
    if not key.has_no_answer and not (evidence and evidence <= set(ids)):
        raise Unusable("the evidence is not in the history")
    order = sorted(range(len(ids)), key=lambda place: parse_time(dates[place]))
    labels = {place: f"{names.getrandbits(64):016x}" for place in order}
    blind, after = [], datetime.min.replace(tzinfo=timezone.utc)
    for place in order:
        # Sessions can begin within the time that the turns of the one before take here.
        turns = _turns(max(parse_time(dates[place]), after), sessions[place])
        after = turns[-1][0] + timedelta(seconds=1) if turns else after
        blind.append(Session(labels[place], turns))
    history = History(f"{names.getrandbits(64):016x}", question, parse_time(item["question_date"]), tuple(blind))
    marked = frozenset(labels[place] for place in order if ids[place] in evidence)
    return history, Key(key.question_id, key.kind, key.question, key.answer, marked)


def _once_each(pairs: list[tuple[str, object]]) -> dict:
    """Python would take the last of two fields with the same name."""
    found = dict(pairs)
    if len(found) != len(pairs):
        raise Unusable(f"a field is given twice, among {sorted(found)}")
    return found


def load(path: Path, seed: int) -> tuple[list[tuple[History, Key]], str]:
    """The histories with their keys, and the checksum of the file."""
    content = path.read_bytes()
    try:
        items = json.loads(content, object_pairs_hook=_once_each)
    except Unusable:
        raise
    except ValueError as error:
        raise Unusable(f"not JSON: {error}") from error
    if not isinstance(items, list) or not items or not all(isinstance(item, dict) for item in items):
        raise Unusable("not a list of questions")
    names, pairs, seen = random.Random(seed), [], set()
    for number, item in enumerate(items):
        try:
            pair = _split(item, names)
        except (Unusable, TypeError, AttributeError) as error:
            raise Unusable(f"question {number}: {error}") from error
        if pair[1].question_id in seen:
            raise Unusable(f"question {number}: its ID is not unique")
        seen.add(pair[1].question_id)
        pairs.append(pair)
    return pairs, hashlib.sha256(content).hexdigest()

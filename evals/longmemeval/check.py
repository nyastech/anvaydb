#!/usr/bin/env python3
"""V13a: tests the harness with made-up histories and stand-in models, through the real server.
Writes JUnit and metrics for the evidence record. `./bolt evals` builds the server and runs it."""

import argparse
import dataclasses
import fcntl
import json
import math
import os
import signal
import socket
import subprocess
import sys
import tempfile
import tomllib
import traceback
import urllib.error
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from time import monotonic, sleep
from unittest import mock
from xml.sax.saxutils import quoteattr

import models
import run
import score
import synthetic
from dataset import FIELDS, TYPES, Key, Unusable, load
from memory import Client, Server, SetupFailed, anvaydb, full_history
from models import Call, Endpoint, Gateway, Ledger, LimitReached, ModelFailed, NoAnswer

WORKLOAD = Path(__file__).resolve().parents[2] / "verification/V13a/workload.toml"


def recorder() -> tuple[type, list[tuple[str, dict]]]:
    """A client that keeps what the server is sent, and where."""
    log = []

    class Recorder(Client):
        def capture(self, scope, **more):
            captured = super().capture(scope, **more)
            log.append((self._token, {"stored": captured.event_id} | more))
            return captured

        def recall(self, scope, query, **more):
            pack = super().recall(scope, query, **more)
            log.append((self._token, {"query": query, "ready": (pack.up_to_date, pack.semantic)} | more))
            return pack

    return Recorder, log


# In USD for a million tokens in each direction.
PRICES = {"reader": (1, 4), "judge": (1, 4), "embedding": (0.1, 0)}


class Lab:
    """A folder, a dataset and stand-ins for one case."""

    def __init__(self, server: Path, items: list[dict], behave=None):
        self.server, self.items = server, items
        self.folder = tempfile.TemporaryDirectory(prefix="anvay-eval-case-")
        self.dataset, self.output = Path(self.folder.name) / "data.json", Path(self.folder.name) / "out"
        self.dataset.write_text(json.dumps(items))
        self.models = synthetic.Models(behave)

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.models.close()
        self.folder.cleanup()

    def run(self, backends, client_class=Client, **changes) -> dict:
        config = synthetic.config(self.models.url, backends, **changes)
        return run.execute(config, self.dataset, self.output, self.server, client_class)

    def lines(self, name: str) -> list[dict]:
        return [json.loads(line) for line in (self.output / name).read_text().splitlines()]


def require(holds: bool, what: object) -> None:
    if not holds:
        raise AssertionError(what)


def refused(kind: type, call) -> str:
    try:
        call()
    except kind as error:
        return str(error)
    raise AssertionError(f"no {kind.__name__}")


def leaks(items: list[dict], texts: list[str]) -> int:
    """How many of the texts have something that must stay hidden."""
    hidden = {"has_answer", *TYPES}
    for item in items:
        hidden |= {item["question_id"], *item["haystack_session_ids"]}
        # An answer that no conversation has word for word.
        if item["answer"] not in json.dumps(item["haystack_sessions"]):
            hidden.add(item["answer"])
    return sum(any(secret in text for secret in hidden) for text in texts)


def hidden_things_stay_hidden(server: Path) -> None:
    items = synthetic.make(14, 4, 11)
    require(leaks(items, [items[0]["question_id"], items[3]["answer"], "nothing"]) == 2, "the check finds nothing")
    client, log = recorder()
    with Lab(server, items) as lab:
        lab.run(["lexical", "hybrid", "full-history", "no-memory"], client)
        sent = [json.dumps(entry, default=str) for _, entry in log]
        texts = sent + lab.models.prompts["reader"] + lab.models.prompts["embedding"]
        require(len(texts) > 500 and leaks(items, texts) == 0, "something hidden was sent")


def turns_arrive_in_order(server: Path) -> None:
    items = synthetic.make(3, 5, 12)
    for item in items:
        for name in ("haystack_session_ids", "haystack_dates", "haystack_sessions"):
            item[name].reverse()
    # Two that begin at once, and the next before the turns of these have had a second each.
    items[0]["haystack_dates"] = ["2023/05/01 10:00"] * 2 + ["2023/04/01 10:00"] * 3
    # So slow that a question asked at once would come before the vectors.
    slow = lambda name, texts: sleep(0.3) if name == "embedding" and len(texts) > 1 else None
    for backend, semantic in (("lexical", "off"), ("hybrid", "ok")):
        client, log = recorder()
        with Lab(server, items, slow) as lab:
            lab.run([backend], client)
        stores = {}
        for token, entry in log:
            stores.setdefault(token, []).append(entry)
        require(len(stores) == len(items), "not one store for each history")
        asked = {check_store(items, entries, (True, semantic)) for entries in stores.values()}
        require(len(asked) == len(items), "a history got another question")


def check_store(items: list[dict], entries: list[dict], ready: tuple[bool, str]) -> str:
    times = [entry["observed_at"] for entry in entries if "stored" in entry]
    require(times == sorted(times) and len(set(times)) == len(times), "the turns are not in order")
    recalls = [entry for entry in entries if "query" in entry]
    item = next(item for item in items if item["question"] == recalls[-1]["query"])
    require(len(times) == sum(map(len, item["haystack_sessions"])), "a turn is missing")
    require(entries.index(recalls[0]) == len(times), "it was asked before all was stored")
    before = [entry["ready"] for entry in recalls if entry["query"] != item["question"]]
    require(before[-1] == ready, f"it was asked too early: {before}")
    return item["question_id"]


def the_context_keeps_its_limit(server: Path) -> None:
    with Lab(server, synthetic.make(3, 12, 21)) as lab:
        lab.run(["lexical"], limits={"events": 5, "context_bytes": 300})
        sizes = [len(each["context"].encode()) for each in lab.lines("found.jsonl")]
        require(all(200 < size <= 300 for size in sizes), sizes)
        refused(Unusable, lambda: lab.run(["lexical"], limits={"events": 50, "context_bytes": 1000}))


def scores_are_right(_: Path) -> None:
    near = lambda one, two: math.isclose(one, two, abs_tol=1e-12)
    found = score.ranking(["x", "a", "y", "z", "w", "b"], frozenset("ab"))
    gain = (1 + 1 / math.log2(6)) / 2
    wanted = {"recall_any@5": 1, "recall_all@5": 0, "recall_any@10": 1, "recall_all@10": 1, "ndcg@10": gain}
    require(found.keys() == wanted.keys() and all(near(found[name], wanted[name]) for name in wanted), found)
    require(score.ranking([], frozenset("a")) == dict.fromkeys(wanted, 0.0), "nothing was found")
    key = lambda name, kind: Key(name, kind, "q", "a", frozenset("a"))
    keys = {each.question_id: each for each in (
        key("1", "multi-session"), key("2", "multi-session"), key("3", "multi-session"), key("4_abs", "knowledge-update"),
    )}
    record = lambda name, correct, sessions: {"question_id": name, "correct": correct, "sessions": sessions, "error": None}
    one = [record("1", True, ["a"]), record("2", False, []), record("3", False, ["b"]), record("4_abs", True, ["b"])]
    two = [record(name, True, None) for name in keys]
    total = score.summary(one, keys, 1)
    require(total["accuracy"] == 0.5 and near(total["mean_of_types"], (1 / 3 + 1) / 2), total)
    require(total["without_answer"] == {"questions": 1, "accuracy": 1.0}, total)
    require(near(total["retrieval"]["recall_any@5"], 1 / 3), "a question without an answer was ranked")
    require(score.summary(two, keys, 1)["retrieval"] is None, "a ranking without a search")
    mixed = [record(str(number), number % 3 == 0, None) for number in range(50)]
    many = {each["question_id"]: key(each["question_id"], "multi-session") for each in mixed}
    require(score.summary(mixed, many, 1) == score.summary(mixed[::-1], many, 1), "the order of the answers matters")
    change = score.difference(one, two, 1)
    require((change["difference"], change["only_first"], change["only_second"]) == (0.5, 0, 2), change)
    # 60 of 100: the exact interval of the binomial distribution is 0.50 to 0.69.
    low, high = score.interval([1.0] * 60 + [0.0] * 40, 1)
    require(abs(low - 0.50) <= 0.02 and abs(high - 0.69) <= 0.02, (low, high))
    refused(ValueError, lambda: score.summary(one[1:], keys, 1))
    require([score.label(reply) for reply in ("Yes.", "no", "")] == [True, False, False], "labels")


def failures_count_as_wrong(server: Path) -> None:
    def behave(name: str, number: int):
        if name == "reader" and number == 4:
            sleep(1)
        # The second only asks whether the reader works at all.
        return {1: (400, ""), 3: (200, "")}.get(number) if name == "reader" else None

    with Lab(server, synthetic.make(7, 3, 13), behave) as lab:
        config = synthetic.config(lab.models.url, ["full-history"], workers=1)
        config["reader"] |= {"timeout_s": 0.3, "tries": 1}
        total = run.execute(config, lab.dataset, lab.output, server)["backends"]["full-history"]
        require((total["questions"], total["failed"], total["accuracy"]) == (7, 3, 4 / 7), total)
        errors = [each["error"] for each in lab.lines("answers.jsonl") if each["error"]]
        require(errors == ["reader: status 400", "the reader answered nothing", "reader: too late"], errors)
        require(len(lab.models.prompts["judge"]) == 8, "a missing answer was judged")
        report = json.loads((lab.output / "report.json").read_text())
        require(report["judged_again"] == {"answers": 4, "changed": 0}, "a missing answer passes for judged again")
        require(len(lab.lines("hypotheses-full-history.jsonl")) == 7, "a question is missing")


class Dropped(Client):
    """One connection is lost while the search catches up. All others work."""

    lost = False

    def recall(self, scope, query, **more):
        if query == "ready" and not self.lost:
            self.lost = True
            raise anvaydb.ConnectionFailed("reset")
        return super().recall(scope, query, **more)


def damaged(question: str) -> type[Client]:
    """The model works, but the server cannot read its vectors for this question."""

    class Damaged(Client):
        def recall(self, scope, query, **more):
            pack = super().recall(scope, query, **more)
            return dataclasses.replace(pack, semantic="unavailable") if query == question else pack

    return Damaged


class Foreign(Client):
    def recall(self, scope, query, **more):
        pack = super().recall(scope, query, **more)
        return dataclasses.replace(pack, events=tuple(dataclasses.replace(event, id="other") for event in pack.events))


def failures_of_the_server_count_as_wrong(server: Path) -> None:
    items = synthetic.make(2, 2, 23)
    first, second = (item["question"] for item in items)
    slow_batches = lambda name, texts: sleep(0.7) if name == "embedding" and len(texts) > 1 else None
    # What is slow for one history is no excuse for the server of another.
    slow_beside = lambda name, texts: sleep(1.2) if name == "embedding" and first in texts and next(times, None) else None
    times = iter((1, 1))
    with tempfile.TemporaryDirectory() as folder:
        ending = Path(folder) / "server"
        ending.write_text("#!/bin/sh\necho listening on http://127.0.0.1:1\n")
        ending.chmod(0o755)
        for binary, backend, client, behave, failed, wanted in (
            (server, "lexical", Dropped, None, 2, "reset"),
            (server, "lexical", Foreign, None, 2, "never stored"),
            (ending, "lexical", Client, None, 2, ""),
            (server, "hybrid", damaged(second), slow_batches, 1, "was unavailable, 1 times"),
            (server, "hybrid", damaged(second), slow_beside, 1, "was unavailable, 1 times"),
        ):
            with Lab(binary, items, behave) as lab:
                total = lab.run([backend], client, workers=2)["backends"][backend]
                errors = [each["error"] for each in lab.lines("answers.jsonl") if each["error"]]
                require((total["questions"], total["failed"], len(errors)) == (2, failed, failed), (total, errors))
                require(all(wanted in error for error in errors), errors)


def failures_of_the_embedding_model_stop_the_run(server: Path) -> None:
    items = synthetic.make(1, 2, 24)
    question = items[0]["question"]

    def replies(change):
        def reply(models, body):
            status, content = synthetic.Models.reply(models, body)
            return change(content) if question in body.get("input", ()) else (status, content)
        return reply

    def hang(content):
        sleep(1.5)
        return 200, content

    # No vectors, none that can be used, and none in time.
    changes = (lambda _: (500, {}), lambda content: (200, content | {"data": [{"embedding": content["data"][0]["embedding"]}]}), hang)

    def stops(change) -> None:
        with Lab(server, items) as lab:
            lab.models.reply = replies(change).__get__(lab.models)
            refused(SetupFailed, lambda: lab.run(["hybrid"], workers=1))
            require(not (lab.output / "answers.jsonl").exists(), "it was held against AnvayDB")

    with ThreadPoolExecutor() as pool:
        list(pool.map(stops, changes))
    with Lab(server, items) as lab:
        # Whatever the usage looks like, the vectors are good.
        lab.models.reply = replies(lambda content: (200, content | {"usage": [1]})).__get__(lab.models)
        require(lab.run(["hybrid"], workers=1)["backends"]["hybrid"]["failed"] == 0, "the form of the usage matters")


def vectors_are_checked_like_in_the_server(_: Path) -> None:
    with tempfile.TemporaryDirectory() as folder:
        config = synthetic.config("http://127.0.0.1:1", ["hybrid"])["embedding"] | {"dimension": 2}
        gateway = Gateway(config, Ledger(Path(folder) / "ledger", 1, PRICES))
        try:
            body = json.dumps({"input": ["one", "two"]}).encode()
            good = {"index": 0, "embedding": [0.5, 1]}
            for other, usable in (
                ({"index": 1}, True), ({}, False), ({"index": 2}, False), ({"index": None}, False),
                ({"index": 1.0}, False), ({"index": True}, False), ({"index": 1, "embedding": [1, 0]}, True),
                *(({"index": 1, "embedding": each}, False) for each in (
                    [1], [0, 0], [math.nan, 1], [None, 1], None, [True, 1], [1e100, 1], [1e-60, 0], ["1", 1],
                )),
            ):
                content = json.dumps({"data": [good | other, good]}).encode()
                require(gateway.has_vectors(body, content) == usable, other)
            padded = json.dumps({"data": [good | {"index": 1}, good], "more": " " * 66000}).encode()
            require(not gateway.has_vectors(json.dumps({"input": ["one", "two"]}).encode(), padded), "more than the server reads")
            item = b'{"index": 0, "embedding": [1, 1]}'
            for content, usable in (
                (b'{"data": [%s]}' % item, True), (b'{"data": [], "data": [%s]}' % item, False),
                (b'{"data": [{"index": 1, "index": 0, "embedding": [1, 1]}]}', False),
                (b'{"data": [{"index": 0, "embedding": [1, 1], "more": 1, "more": 2}]}', True),
                (b'{"data": [%s], "index": 1, "index": 2, "usage": {"data": 1, "data": 2}}' % item, True),
                (b'{"data": [%s], "more": NaN}' % item, False), (b'\xef\xbb\xbf{"data": [%s]}' % item, False),
                (b'{"data": [{"index": -0, "embedding": [1, 1]}]}', False), (b'{"data": [{"index": 0, "embedding": [-0, 1]}]}', True),
            ):
                require(gateway.has_vectors(b'{"input": "one"}', content) == usable, content)
            with gateway.meter() as meter:
                require(list(gateway.meters.values()) == [meter], "a server without a meter")
            require(not gateway.meters, "it keeps the texts, and the token still works")
            meter, now = models.Meter(gateway, ["ready", "why"]), monotonic()
            body = lambda *texts: json.dumps({"input": texts}).encode()
            require([meter.begin(now, body(*each)).within for each in (["why"], ["why", "a"], ["a"])] == [0.5, 29, 29], "limits")
            why, batch = lambda *end: Call(now - 5, frozenset(["why"]), 0.5, end or None), lambda *end: Call(now - 4, frozenset("ab"), 29, end or None)
            one = Call(now - 3, frozenset("a"), 29, (1, True))
            for calls, all_of_them, of_question in (
                ([], None, None), ([why(0.4, True)], True, True), ([why(0.7, True)], False, False), ([why()], False, False),
                ([batch(1, True)], True, None), ([batch()], None, None),
                # What fails stays known while it is tried again, and is not hidden by what works.
                ([batch(1, False), batch()], False, None), ([batch(1, False), one], False, None),
                ([batch(1, False), one, batch(1, True)], True, None),
            ):
                meter.calls = calls
                require((meter.delivered(), meter.delivered("why")) == (all_of_them, of_question), calls)
            meter.calls = [why(0.1, True)]
            require(meter.delivered("why", now - 1) is None, "an earlier call")
            # The server sends less than the question if it is long, or has spaces around it.
            for question, sent in ((" why\u3000\n", "why"), ("\x1fwhy", "\x1fwhy"), ("a" * 8191 + "é", "a" * 8191), (" " + "a" * 8193, "a" * 8192)):
                meter = models.Meter(gateway, [question])
                call = meter.begin(now - 5, body(sent))
                call.outcome = 0.7, True
                require((call.within, meter.delivered(question)) == (0.5, False), sent[-9:])
        finally:
            gateway.close()


def slow_replies_are_too_late(_: Path) -> None:
    """Each byte comes in time, but not all of them."""
    with socket.create_server(("127.0.0.1", 0)) as listener:
        # As if finding the address had taken all of the time: nothing would end the reply any more.
        connected: list = []
        request = urllib.request.Request(f"http://127.0.0.1:{listener.getsockname()[1]}", b"{}")
        request.timeout = 1
        refused(urllib.error.URLError, lambda: models._Http(connected, monotonic()).http_open(request))
        require(not connected, "it goes on with a connection that came too late")
    start, rest = b"HTTP/1.1 200 OK\r\n", b"Content-Length: 40\r\n\r\n"
    for at_once, slowly in ((start + rest, b" " * 40), (start + b"X: ", b"a" * 40 + b"\r\n" + rest)):
        with socket.create_server(("127.0.0.1", 0)) as listener, tempfile.TemporaryDirectory() as folder:
            def trickle(at_once=at_once, slowly=slowly, listener=listener) -> None:
                connection, _ = listener.accept()
                with connection:
                    connection.recv(65536)
                    connection.sendall(at_once)
                    try:
                        for byte in slowly:
                            connection.sendall(bytes([byte]))
                            sleep(0.05)
                    except OSError:
                        pass

            config = {"url": f"http://127.0.0.1:{listener.getsockname()[1]}"}
            endpoint = Endpoint("reader", config, Ledger(Path(folder) / "ledger", 1, PRICES))
            with ThreadPoolExecutor() as pool:
                pool.submit(trickle)
                started = monotonic()
                refused(TimeoutError, lambda: endpoint.send(b"{}", 0.3))
                require(monotonic() - started < 0.6, "it waited for the rest")


def broken_models_stop_the_run(server: Path) -> None:
    for name, reply in [("reader", (401, "")), ("reader", (429, "")), ("reader", (503, "")), ("reader", (400, ""))] + [
        ("judge", reply) for reply in ((500, ""), (400, ""), (200, ""))
    ]:
        broken = lambda model, number, name=name, reply=reply: reply if model == name and number > 2 else None
        with Lab(server, synthetic.make(7, 3, 15), broken) as lab:
            refused(ModelFailed, lambda: lab.run(["full-history"], workers=1))
            require(not (lab.output / "report.json").exists(), f"a score with {name} at {reply}")
            require(not any(each["error"] for each in lab.lines("answers.jsonl")), "it was held against a question")
            lab.models.behave = None
            total = lab.run(["full-history"], workers=1)
            require(total["backends"]["full-history"]["accuracy"] == 1 and not total["comparable"], total)
    with tempfile.TemporaryDirectory() as folder:
        model = run.Model("reader", synthetic.config("http://127.0.0.1:1", ["no-memory"])["reader"], Ledger(Path(folder) / "x", 1, PRICES))
        for error, kind in ((urllib.error.URLError(TimeoutError("timed out")), ModelFailed), (TimeoutError("timed out"), NoAnswer)):
            model.send = mock.Mock(side_effect=error)
            refused(kind, lambda: model.ask("a question"))
    # A wrong setting is refused like a prompt that is too long, but for every prompt.
    with Lab(server, synthetic.make(2, 3, 15), lambda name, _: (400, "")) as lab:
        refused(ModelFailed, lambda: lab.run(["full-history"], workers=1))
        require(not (lab.output / "answers.jsonl").exists(), "a wrong setting was held against a question")
    official = {"model": score.JUDGE, "max_output_tokens": 10, "options": {"temperature": 0}}
    require(score.is_official(official, score.DATASET, {score.JUDGE}), "the official judge")
    gates = [{"metric": "least", "min": 1}, {"metric": "most", "max": 0}]
    require(beyond({"least": 0, "most": 1}, gates) == ["least", "most"], "a missed limit")
    require(beyond({"least": 1, "most": 0}, gates) == [], "a kept limit")
    for judged in (set(), {"None"}, {score.JUDGE, "other"}):
        require(not score.is_official(official, score.DATASET, judged), "another model judged")
    for change, data in (({}, "other"), ({"model": "other"}, score.DATASET), ({"options": {"temperature": 1}}, score.DATASET)):
        require(not score.is_official(official | change, data, {score.JUDGE}), (change, data))


def slow_vectors_are_not_held_against_a_question(server: Path) -> None:
    items = synthetic.make(2, 3, 19)
    questions, times = {item["question"] for item in items}, [2]

    def slow(name: str, texts: list[str]) -> None:
        if name == "embedding" and questions & set(texts) and times[0] > 0:
            times[0] -= 1
            sleep(1.2)

    with Lab(server, items, slow) as lab:
        require(lab.run(["hybrid"], workers=1)["backends"]["hybrid"]["failed"] == 0, "a slow vector")
        require(lab.lines("answers.jsonl")[0]["recall_tries"] == 3, "words alone passed for meaning")


def spending_stays_within_its_limit(server: Path) -> None:
    with Lab(server, synthetic.make(7, 3, 16)) as lab:
        refused(LimitReached, lambda: lab.run(["full-history"], usd_limit=0.003))
        spent = Ledger(lab.output / "spending.jsonl", 0, run.prices(synthetic.config(lab.models.url, ["no-memory"]))).spent()
        require(0 < spent <= 0.003, spent)
        require(0 < len(lab.models.prompts["reader"]) < 7, "all or none were asked")
        # The rest needs only a higher limit.
        lab.run(["full-history"], usd_limit=1)
        require(len(lab.models.prompts["reader"]) == 7, "asked again")
    with Lab(server, synthetic.make(7, 3, 16)) as lab:
        config = synthetic.config(lab.models.url, ["hybrid"], usd_limit=0.01)
        config["embedding"]["usd_per_million_tokens"] = 1000
        refused(LimitReached, lambda: run.execute(config, lab.dataset, lab.output, server))
        require(not lab.models.prompts["embedding"], "vectors beyond the limit")
    with Lab(server, synthetic.make(2, 3, 16)) as lab:
        lab.run(["hybrid"])
        paid = [call["usage"]["prompt_tokens"] for call in lab.lines("spending.jsonl") if "prompt_tokens" in call.get("usage", {})]
        # Also the questions, and the texts that only show whether the vectors are there.
        made = sum(len(lab.models.prompts[name]) for name in ("reader", "judge")) + lab.models.embedded
        require(len(paid) == made, (len(paid), made))
    with Lab(server, synthetic.make(1, 3, 16), lambda name, number: (503, "")) as lab:
        refused(ModelFailed, lambda: lab.run(["no-memory"]))
        calls = lab.lines("spending.jsonl")
        # The most output that is allowed, and the prompt, for each of two tries.
        require(len(calls) == 2 and all(call["tokens"][0] > 100 and call["tokens"][1] == 100 for call in calls), calls)
    for options in ({"max_tokens": 50_000}, {"n": 5}, {"tools": []}, {"service_tier": "priority"}):
        config = synthetic.config("http://127.0.0.1:1", ["no-memory"])
        with tempfile.TemporaryDirectory() as folder:
            refused(ValueError, lambda: run.Model("reader", config["reader"] | {"options": options}, Ledger(Path(folder) / "x", 1, PRICES)))
        with tempfile.TemporaryDirectory() as folder:
            wrong = config["reader"] | {"limit_field": "n"}
            refused(ValueError, lambda: run.Model("reader", wrong, Ledger(Path(folder) / "x", 1, PRICES)))
    lost_calls_count()
    late_calls_are_waited_for()


def late_calls_are_waited_for() -> None:
    """The server gives up on a slow vector, and it is paid for all the same."""
    models = synthetic.Models(lambda *_: sleep(0.5))
    with tempfile.TemporaryDirectory() as folder:
        ledger = Ledger(Path(folder) / "x", 1, PRICES)
        gateway = Gateway(synthetic.config(models.url, ["hybrid"])["embedding"], ledger)
        lent = gateway.meter()
        token = lent.__enter__().token
        body = json.dumps({"model": "m", "input": ["a word " * 9]}).encode()
        send = lambda token: urllib.request.urlopen(
            urllib.request.Request(gateway.url, body, {"Authorization": f"Bearer {token}"}), timeout=0.2,
        )
        refused(urllib.error.URLError, lambda: send("another"))
        require(not models.embedded and not (Path(folder) / "x").exists(), "any program can use the key")
        refused(TimeoutError, lambda: send(token))
        # One that never becomes complete does not keep the run from ending.
        with mock.patch.object(gateway.server.RequestHandlerClass, "timeout", 0.3):
            unfinished = socket.create_connection(gateway.server.server_address)
            unfinished.sendall(b"POST / HTTP/1.1\r\nContent-Length: 9\r\nAuthorization: Bearer " + token.encode() + b"\r\n\r\n")
            sleep(0.1)
            started = monotonic()
            gateway.close()
            require(monotonic() - started < 5, "it waited for an unfinished request")
        unfinished.close()
        lines = (Path(folder) / "x").read_text().splitlines()
        require(len(lines) == 2 and "usage" in lines[1], lines)
    models.close()


def lost_calls_count() -> None:
    with tempfile.TemporaryDirectory() as folder:
        path = Path(folder) / "spending.jsonl"
        first = Ledger(path, 1, PRICES)
        first.settle(first.reserve("reader", 500_000), 100_000, 0, {})
        # The program ends before the reply of the second is written down, and while a third is.
        first.reserve("reader", 200_000, 100_000)
        with path.open("a") as file:
            file.write('{"call": 2, "us')
        before, place = path.read_bytes(), path.stat().st_ino
        again = Ledger(path, 1, PRICES)
        require(path.read_bytes() == before[: before.rindex(b"\n") + 1] and path.stat().st_ino == place, "earlier lines")
        require(math.isclose(again.spent(), 0.7), again.spent())
        refused(LimitReached, lambda: again.reserve("reader", 310_000))
        again.reserve("reader", 290_000)
        require(math.isclose(Ledger(path, 1, PRICES).spent(), 0.99), "the line after the cut one")
        # A corrected price also holds for what was spent before.
        dearer = Ledger(path, 1, PRICES | {"reader": (2, 4)})
        require(math.isclose(dearer.spent(), 1.58), dearer.spent())
        refused(LimitReached, lambda: dearer.reserve("judge", 1))


def runs_go_on_without_asking_twice(server: Path) -> None:
    items, backends = synthetic.make(7, 3, 17), ["hybrid", "no-memory"]
    broken = lambda name, number: {("reader", 3): (401, ""), ("judge", 4): (401, "")}.get((name, number)) if name != "embedding" else None
    with Lab(server, items, broken) as lab:
        again = lambda **changes: lab.run(backends, **{"workers": 1} | changes)
        refused(ModelFailed, again)
        refused(ModelFailed, again)
        # The last line was cut off while it was written.
        with (lab.output / "labels.jsonl").open("a") as file:
            file.write('{"backend": "hyb')
        first = again()
        # The judge gets each of 14 answers twice on purpose, and both once more after a failure.
        require(lab.models.order == ["reader"] * 15 + ["judge"] * 29, lab.models.order)
        stored = [text for text in lab.models.prompts["embedding"] if text.startswith(("user: ", "assistant: "))]
        require(len(stored) == sum(len(turns) for item in items for turns in item["haystack_sessions"]), "vectors were made twice")
        require(again(workers=2) == first and len(lab.models.order) == 44, "asked again")
        refused(Unusable, lambda: again(judge_again=1))
        programs = json.loads((lab.output / "manifest.json").read_text())["harness"]
        require({"longmemeval/run.py", "anvaydb/_client.py"} <= programs.keys(), programs)
        with (lab.output / "lock").open("w") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            require("another run" in refused(Unusable, again), "two runs at once")
        lab.dataset.write_text(json.dumps(items[1:]))
        refused(Unusable, again)
    stopping_by_hand(server)


def stopping_by_hand(server: Path) -> None:
    """Ctrl-C reaches all programs of a terminal."""
    with tempfile.TemporaryDirectory() as folder:
        started = Server(server, Path(folder), None)
        # The keys of the models are in the environment of the harness.
        given = Path(f"/proc/{started.process.pid}/environ").read_bytes().split(b"\0")
        require([each.split(b"=")[0] for each in given if each] == [b"ANVAY_DEMO_TOKEN"], "the server got more than it needs")
        apart = os.getpgid(started.process.pid) != os.getpgid(0)
        started.stop()
        require(apart, "Ctrl-C would reach the server")
    with Lab(server, synthetic.make(21, 3, 20), lambda name, _: sleep(0.2) if name == "reader" else None) as lab:
        file = lab.dataset.with_name("config.json")
        file.write_text(json.dumps(synthetic.config(lab.models.url, ["lexical"], workers=2)))
        command = [sys.executable, "-B", run.__file__]
        for name, value in (("config", file), ("dataset", lab.dataset), ("output", lab.output), ("server", server)):
            command += [f"--{name}", value]
        process = subprocess.Popen(command, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
        while len(lab.models.prompts["reader"]) < 4 and process.poll() is None:
            sleep(0.01)
        os.killpg(process.pid, signal.SIGINT)
        require(process.wait(timeout=30) == 130, process.returncode)
        asked, answers = len(lab.models.prompts["reader"]), lab.lines("answers.jsonl")
        require(asked == len(answers) <= 8 and not any(each["error"] for each in answers), (asked, answers))
        subprocess.run(command, check=True, stdout=subprocess.DEVNULL, timeout=60)
        require(len(lab.models.prompts["reader"]) == 21, "asked twice")


def unusable_files_are_refused(server: Path) -> None:
    good = synthetic.make(2, 3, 18)
    changes = [{"question_type": "other"}, {"question_date": "yesterday"}, {"haystack_dates": []}, {"answer": " "}, {"answer": None}, {"question": None}, {"question_id": None}]
    changes += [{"answer_session_ids": ["elsewhere"]}, {"answer_session_ids": []}, {"haystack_sessions": [[{}]] * 3}]
    changes += [{"haystack_session_ids": ["same"] * 3, "answer_session_ids": ["same"]}, {"question_id": good[1]["question_id"]}]
    files = [[good[0] | change, good[1]] for change in changes]
    files += [[{name: good[0][name] for name in FIELDS if name != left}] for left in FIELDS] + [[], {}, ["text"]]
    for items in files:
        with Lab(server, items) as lab:
            refused(Unusable, lambda: lab.run(["full-history"]))
            require(not lab.output.exists() and not any(lab.models.prompts.values()), "something was sent")
    with Lab(server, good) as lab:
        lab.dataset.write_text(json.dumps(good).replace('"answer":', '"answer": "other", "answer":', 1))
        require("twice" in refused(Unusable, lambda: lab.run(["full-history"])), "a repeated field")
        lab.dataset.write_text(json.dumps(good))
        require(len(load(lab.dataset, 1)[0]) == 2, "the good file")
        refused(Unusable, lambda: lab.run(["full-history"], more=1))
        refused(Unusable, lambda: lab.run(["hybrid"], embedding=None))
        refused(Unusable, lambda: lab.run(["lexical"], limits={"events": 51, "context_bytes": 1}))
        wrong = [-1, float("nan"), float("inf"), "1", True, None]
        for field in ("usd_limit", "seed", "workers", "judge_again"):
            for value in wrong:
                refused(Unusable, lambda: lab.run(["lexical"], **{field: value}))
        models = {name: ["usd_per_million_tokens", "max_output_tokens", "tries", "timeout_s", "pause_s"] for name in ("reader", "judge")}
        for name in ("embedding", "reader", "judge"):
            for field in ("url", "model"):
                for value in (None, " ", 1):
                    config = synthetic.config(lab.models.url, ["hybrid"])
                    config[name] = config[name] | {field: value}
                    refused(Unusable, lambda: run.execute(config, lab.dataset, lab.output, server))
                config[name].pop(field)
                refused(Unusable, lambda: run.execute(config, lab.dataset, lab.output, server))
        for name, fields in ({"embedding": ["usd_per_million_tokens", "dimension"]} | models).items():
            for field in fields:
                for value in wrong:
                    config = synthetic.config(lab.models.url, ["hybrid"])
                    prices = name != "embedding" and field == "usd_per_million_tokens"
                    config[name] = config[name] | {field: {"input": 1, "output": value} if prices else value}
                    refused(Unusable, lambda: run.execute(config, lab.dataset, lab.output, server))
        config = synthetic.config(lab.models.url, ["hybrid"])
        config["embedding"]["key_env"] = "NOT_SET_IN_ANY_TEST"
        refused(Unusable, lambda: run.execute(config, lab.dataset, lab.output, server))
        require(not lab.output.exists(), "something was done")
        config = synthetic.config(lab.models.url, ["no-memory"])
        config["reader"] = config["reader"] | {"options": {"tools": []}}
        refused(ValueError, lambda: run.execute(config, lab.dataset, lab.output, server))
        lab.run(["no-memory"])


CASES = (
    ("v13a_01_hidden_things_stay_hidden", hidden_things_stay_hidden),
    ("v13a_02_turns_arrive_in_order_before_the_question", turns_arrive_in_order),
    ("the_context_keeps_its_limit", the_context_keeps_its_limit),
    ("v13a_03_scores_are_right", scores_are_right),
    ("v13a_04_failures_count_as_wrong", failures_count_as_wrong),
    ("v13a_04_failures_of_the_server_count_as_wrong", failures_of_the_server_count_as_wrong),
    ("v13a_05_failures_of_the_embedding_model_stop_the_run", failures_of_the_embedding_model_stop_the_run),
    ("v13a_05_vectors_are_checked_like_in_the_server", vectors_are_checked_like_in_the_server),
    ("v13a_04_slow_replies_are_too_late", slow_replies_are_too_late),
    ("v13a_05_broken_models_stop_the_run", broken_models_stop_the_run),
    ("slow_vectors_are_not_held_against_a_question", slow_vectors_are_not_held_against_a_question),
    ("v13a_06_spending_stays_within_its_limit", spending_stays_within_its_limit),
    ("v13a_07_runs_go_on_without_asking_twice", runs_go_on_without_asking_twice),
    ("v13a_08_unusable_files_are_refused", unusable_files_are_refused),
)


def measure(server: Path) -> dict:
    """The complete run. What the evidence says is worked out here again, without the harness."""
    workload = tomllib.loads(WORKLOAD.read_text())
    items = synthetic.make(workload["questions"], workload["sessions_per_history"], workload["seed"])
    backends = workload["backends"] + workload["controls"]
    limits = {"events": workload["events_per_question"], "context_bytes": workload["context_bytes"]}
    client, log = recorder()
    with Lab(server, items) as lab:
        report = lab.run(backends, client, limits=limits)
        answers = lab.lines("answers.jsonl")
        labels = {(each["backend"], each["alias"]): each["correct"] for each in lab.lines("labels.jsonl")}
        pairs = load(lab.dataset, 1)[0]
        keys = {history.alias: key for history, key in pairs}
        given = {(each["backend"], each["alias"]): each["context"] for each in lab.lines("found.jsonl")}
        given |= {("full-history", history.alias): full_history(history).context for history, _ in pairs}
        sent = [json.dumps(entry, default=str) for _, entry in log]
        leaked = leaks(items, sent + lab.models.prompts["reader"] + lab.models.prompts["embedding"])
    rows, places = [], {item["question_id"]: place for place, item in enumerate(items)}
    for answer in answers:
        key = keys[answer["alias"]]
        there = all(part in given.get((answer["backend"], answer["alias"]), "") for part in key.answer.split(" and "))
        rows.append([answer["backend"], places[key.question_id], key.kind, key.has_no_answer, there, labels[answer["backend"], answer["alias"]]])
    asked = [row for row in rows if not row[3]]
    return {
        "evals": rows, "report": report,
        "metrics": {
            "eval_questions": len(items),
            "eval_backends": len(workload["backends"]),
            "eval_missing": len(backends) * len(items) - len(rows),
            "eval_leaks": leaked,
            "eval_label_mismatches": sum(correct is not (none or there) for *_, none, there, correct in rows),
            "eval_missed_evidence": sum(row[0] in workload["backends"] and not row[4] for row in asked),
            "eval_no_memory_correct": sum(row[0] == "no-memory" and row[5] for row in asked),
            "eval_full_history_accuracy": report["backends"]["full-history"]["accuracy"],
        },
    }


def beyond(metrics: dict, gates: list[dict]) -> list[str]:
    """The metrics that miss a limit of the workload."""
    fits = lambda gate, value: gate.get("min", value) <= value <= gate.get("max", value)
    return [gate["metric"] for gate in gates if not fits(gate, metrics[gate["metric"]])]


def attempt(case, server: Path) -> tuple[float, str | None]:
    started = monotonic()
    try:
        case(server)
        return monotonic() - started, None
    except Exception:
        return monotonic() - started, traceback.format_exc()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--server", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    options = parser.parse_args()
    options.output.mkdir(parents=True, exist_ok=True)
    server = options.server.resolve()
    with ThreadPoolExecutor(4) as pool:
        attempts = list(pool.map(lambda case: attempt(case[1], server), CASES))
    results = [(name, *each) for (name, _), each in zip(CASES, attempts, strict=True)]
    rows = []
    for name, seconds, failure in results:
        print(f"[{'ERROR' if failure else 'OK'}] {name} in {seconds:.1f} s\n{failure or ''}".rstrip(), flush=True)
        inner = f"<failure message={quoteattr(failure)}/>" if failure else ""
        rows.append(f'<testcase classname="evals" name="{name}" time="{seconds:.3f}">{inner}</testcase>')
    failed = sum(failure is not None for *_, failure in results)
    suite = f'<testsuite name="evals" tests="{len(rows)}" failures="{failed}">{"".join(rows)}</testsuite>'
    (options.output / "tests.xml").write_text(f"<testsuites>{suite}</testsuites>\n")
    if failed:
        return 1
    measured = measure(server)
    (options.output / "v13a-metrics.json").write_text(json.dumps(measured, indent=1) + "\n")
    print(json.dumps(measured["metrics"], indent=2))
    missed = beyond(measured["metrics"], tomllib.loads(WORKLOAD.read_text())["gate"])
    print("\n".join(f"[ERROR] beyond its limit: {name}" for name in missed))
    return 1 if missed else 0


if __name__ == "__main__":
    sys.exit(main())

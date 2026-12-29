#!/usr/bin/env python3
"""V13a: tests the harness with made-up histories and stand-in models, through the real server.
Writes JUnit and metrics for the evidence record. `./bolt evals` builds the server and runs it."""

import argparse
import json
import math
import sys
import tempfile
import tomllib
import traceback
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from time import monotonic, sleep
from xml.sax.saxutils import quoteattr

import run
import score
import synthetic
from dataset import FIELDS, TYPES, Key, Unusable, load
from memory import Client
from models import Ledger, LimitReached, ModelFailed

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
            log.append((self._token, {"query": query, "up_to_date": pack.up_to_date} | more))
            return pack

    return Recorder, log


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
    client, log = recorder()
    with Lab(server, items) as lab:
        lab.run(["lexical"], client)
    stores = {}
    for token, entry in log:
        stores.setdefault(token, []).append(entry)
    require(len(stores) == len(items), "not one store for each history")
    questions = set()
    for entries in stores.values():
        times = [entry["observed_at"] for entry in entries if "stored" in entry]
        require(times == sorted(times) and len(set(times)) == len(times), "the turns are not in order")
        asked = [entry for entry in entries if "query" in entry]
        item = next(item for item in items if item["question"] == asked[-1]["query"])
        require(len(times) == sum(map(len, item["haystack_sessions"])), "a turn is missing")
        require(entries.index(asked[0]) == len(times) and asked[-2]["up_to_date"], "it was asked too early")
        questions.add(item["question_id"])
    require(len(questions) == len(items), "a history got another question")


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
    change = score.difference(one, two, 1)
    require((change["difference"], change["only_first"], change["only_second"]) == (0.5, 0, 2), change)
    # 60 of 100: the exact interval of the binomial distribution is 0.50 to 0.69.
    low, high = score.interval([1.0] * 60 + [0.0] * 40, 1)
    require(abs(low - 0.50) <= 0.02 and abs(high - 0.69) <= 0.02, (low, high))
    refused(ValueError, lambda: score.summary(one[1:], keys, 1))
    require([score.label(reply) for reply in ("Yes.", "no", "")] == [True, False, False], "labels")


def failures_count_as_wrong(server: Path) -> None:
    def behave(name: str, number: int):
        # Each question gets two tries, one after the other: refused, failing twice, and empty.
        return {1: (400, ""), 2: (500, ""), 3: (503, ""), 4: (200, "")}.get(number) if name == "reader" else None

    with Lab(server, synthetic.make(7, 3, 13), behave) as lab:
        total = lab.run(["full-history"], workers=1, judge_again=0)["backends"]["full-history"]
        require((total["questions"], total["failed"], total["accuracy"]) == (7, 3, 4 / 7), total)
        errors = [each["error"] for each in lab.lines("answers.jsonl") if each["error"]]
        require(errors == ["reader: status 400", "reader: status 503", "the reader answered nothing"], errors)
        require(len(lab.models.prompts["judge"]) == 4, "a missing answer was judged")
        require(len(lab.lines("hypotheses-full-history.jsonl")) == 7, "a question is missing")
    slow = lambda name, number: sleep(1) if name == "reader" and number == 1 else None
    with Lab(server, synthetic.make(3, 3, 14), slow) as lab:
        config = synthetic.config(lab.models.url, ["full-history"], workers=1)
        config["reader"] |= {"timeout_s": 0.3, "tries": 1}
        total = run.execute(config, lab.dataset, lab.output, server)["backends"]["full-history"]
        require((total["questions"], total["failed"]) == (3, 1), total)
        require("TimeoutError" in lab.lines("answers.jsonl")[0]["error"], "another error")


def judges_are_never_replaced(server: Path) -> None:
    broken = lambda name, number: (500, "") if name == "judge" and number > 2 else None
    with Lab(server, synthetic.make(7, 3, 15), broken) as lab:
        refused(ModelFailed, lambda: lab.run(["full-history"]))
        require(not (lab.output / "report.json").exists(), "a score without a judge")
        lab.models.behave = None
        require(lab.run(["full-history"])["comparable"] is False, "another judge passes for the official one")
    with Lab(server, synthetic.make(7, 3, 15)) as lab:
        config = synthetic.config(lab.models.url, ["full-history"])
        config["judge"]["model"] = score.JUDGE
        require(run.execute(config, lab.dataset, lab.output, server)["comparable"] is True, "the official judge")


def spending_stays_within_its_limit(server: Path) -> None:
    with Lab(server, synthetic.make(7, 3, 16)) as lab:
        refused(LimitReached, lambda: lab.run(["full-history"], usd_limit=0.003))
        spent = Ledger(lab.output / "spending.jsonl", 0).spent()
        require(0 < spent <= 0.003, spent)
        require(0 < len(lab.models.prompts["reader"]) < 7, "all or none were asked")
    with tempfile.TemporaryDirectory() as folder:
        path = Path(folder) / "spending.jsonl"
        first = Ledger(path, 1)
        first.settle(first.reserve(0.5, "reader"), 0.1, {})
        # The program ends before the reply of the second is written down.
        first.reserve(0.6, "reader")
        again = Ledger(path, 1)
        require(math.isclose(again.spent(), 0.7), again.spent())
        refused(LimitReached, lambda: again.reserve(0.31, "reader"))
        again.reserve(0.29, "reader")


def runs_go_on_without_asking_twice(server: Path) -> None:
    items = synthetic.make(7, 3, 17)
    broken = lambda name, number: (400, "") if name == "judge" and number == 4 else None
    with Lab(server, items, broken) as lab:
        refused(ModelFailed, lambda: lab.run(["lexical", "no-memory"], workers=1))
        # The last line was cut off while it was written.
        with (lab.output / "labels.jsonl").open("a") as file:
            file.write('{"backend": "lex')
        lab.models.behave = None
        first = lab.run(["lexical", "no-memory"], workers=1)
        for name in ("reader", "judge"):
            prompts = lab.models.prompts[name]
            # The judge is asked twice about the same answer on purpose, and once more after its failure.
            require(len(prompts) == {"reader": 14, "judge": 29}[name], (name, len(prompts)))
        require(lab.run(["lexical", "no-memory"], workers=1) == first, "another report")
        require(len(lab.models.prompts["judge"]) == 29, "asked again")
        refused(Unusable, lambda: lab.run(["lexical", "no-memory"], workers=1, judge_again=1))
        lab.dataset.write_text(json.dumps(items[1:]))
        refused(Unusable, lambda: lab.run(["lexical", "no-memory"], workers=1))


def unusable_files_are_refused(server: Path) -> None:
    good = synthetic.make(2, 3, 18)
    changes = [{"question_type": "other"}, {"question_date": "yesterday"}, {"haystack_dates": []}, {"answer": " "}]
    changes += [{"answer_session_ids": ["elsewhere"]}, {"answer_session_ids": []}, {"haystack_sessions": [[{}]] * 3}]
    changes += [{"haystack_session_ids": ["same"] * 3, "answer_session_ids": ["same"]}, {"question_id": good[1]["question_id"]}]
    files = [[good[0] | change, good[1]] for change in changes]
    files += [[{name: good[0][name] for name in FIELDS if name != left}] for left in FIELDS] + [[], {}, ["text"]]
    for items in files:
        with Lab(server, items) as lab:
            refused(Unusable, lambda: lab.run(["full-history"]))
            require(not lab.output.exists() and not any(lab.models.prompts.values()), "something was sent")
    with Lab(server, good) as lab:
        require(len(load(lab.dataset, 1)[0]) == 2, "the good file")
        refused(Unusable, lambda: lab.run(["full-history"], more=1))
        refused(Unusable, lambda: lab.run(["hybrid"], embedding=None))


CASES = (
    ("v13a_01_hidden_things_stay_hidden", hidden_things_stay_hidden),
    ("v13a_02_turns_arrive_in_order_before_the_question", turns_arrive_in_order),
    ("v13a_03_scores_are_right", scores_are_right),
    ("v13a_04_failures_count_as_wrong", failures_count_as_wrong),
    ("v13a_05_judges_are_never_replaced", judges_are_never_replaced),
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
        keys = {history.alias: key for history, key in load(lab.dataset, 1)[0]}
        sent = [json.dumps(entry, default=str) for _, entry in log]
        leaked = leaks(items, sent + lab.models.prompts["reader"] + lab.models.prompts["embedding"])
    rows = []
    for answer in answers:
        key = keys[answer["alias"]]
        there = all(part in answer["context"] for part in key.answer.split(" and "))
        rows.append([answer["backend"], key.kind, key.has_no_answer, there, labels[answer["backend"], answer["alias"]]])
    asked = [row for row in rows if not row[2]]
    return {
        "evals": rows, "report": report,
        "metrics": {
            "eval_questions": len(items),
            "eval_backends": len(workload["backends"]),
            "eval_missing": len(backends) * len(items) - len(rows),
            "eval_leaks": leaked,
            "eval_label_mismatches": sum(correct is not (none or there) for _, _, none, there, correct in rows),
            "eval_missed_evidence": sum(row[0] in workload["backends"] and not row[3] for row in asked),
            "eval_no_memory_correct": sum(row[0] == "no-memory" and row[4] for row in asked),
            "eval_full_history_accuracy": report["backends"]["full-history"]["accuracy"],
        },
    }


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
    return 0


if __name__ == "__main__":
    sys.exit(main())

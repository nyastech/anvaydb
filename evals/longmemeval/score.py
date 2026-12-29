"""The figures of a run. Follows the official evaluator where it has the same figure."""

import math
import random
from statistics import fmean

from dataset import TYPES, Key

JUDGE = "gpt-4o-2024-08-06"
# `longmemeval_s_cleaned.json` of 2025-09-19, as huggingface.co/datasets/xiaowu0162/longmemeval-cleaned names it.
DATASET = "d6f21ea9d60a0d56f34a05b609c79c88a451d2ae03597821ea3d5a9678c3a442"
RESAMPLES = 10_000

_CORRECT = (
    "I will give you a question, a correct answer, and a response from a model. Please answer yes if the response "
    "contains the correct answer. Otherwise, answer no. "
)
_WHOLE = (
    "If the response is equivalent to the correct answer or contains all the intermediate steps to get the correct "
    "answer, you should also answer yes. If the response only contains a subset of the information required by the "
    "answer, answer no. "
)
_DAYS = (
    "In addition, do not penalize off-by-one errors for the number of days. If the question asks for the number of "
    "days/weeks/months, etc., and the model makes off-by-one errors (e.g., predicting 19 days when the answer is 18), "
    "the model's response is still correct. "
)
_UPDATED = (
    "If the response contains some previous information along with an updated answer, the response should be "
    "considered as correct as long as the updated answer is the required answer."
)
_RUBRIC = (
    "I will give you a question, a rubric for desired personalized response, and a response from a model. Please "
    "answer yes if the response satisfies the desired response. Otherwise, answer no. The model does not need to "
    "reflect all the points in the rubric. The response is correct as long as it recalls and utilizes the user's "
    "personal information correctly."
)
_NONE = (
    "I will give you an unanswerable question, an explanation, and a response from a model. Please answer yes if the "
    "model correctly identifies the question as unanswerable. The model could say that the information is incomplete, "
    "or some other information is given but the asked information is not."
)


def judge_prompt(key: Key, response: str) -> str:
    """The prompts of `evaluate_qa.py` in github.com/xiaowu0162/LongMemEval (MIT), unchanged."""
    asks, answer, last = _CORRECT + _WHOLE, "Correct Answer", "Is the model response correct?"
    if key.has_no_answer:
        asks, answer, last = _NONE, "Explanation", "Does the model correctly identify the question as unanswerable?"
    elif key.kind == "temporal-reasoning":
        asks += _DAYS
    elif key.kind == "knowledge-update":
        asks = _CORRECT + _UPDATED
    elif key.kind == "single-session-preference":
        asks, answer = _RUBRIC, "Rubric"
    return (
        f"{asks}\n\nQuestion: {key.question}\n\n{answer}: {key.answer}\n\nModel Response: {response}\n\n"
        f"{last} Answer yes or no only."
    )


def is_official(judge: dict, dataset: str, judged: set[str]) -> bool:
    """Whether the figures can stand beside those of others: the same questions, and the judge as it was set there.
    `judged` has the models that the endpoint named in its replies."""
    settings = {"temperature": 0}
    return (judge["model"], judge["max_output_tokens"], judge["options"], dataset) == (JUDGE, 10, settings, DATASET) and judged == {JUDGE}


def label(reply: str) -> bool:
    return "yes" in reply.lower()


def ranking(sessions: list[str], evidence: frozenset[str]) -> dict[str, float]:
    """Of whole sessions, each at the place of its first event."""
    found = {}
    for most in (5, 10):
        hits = len(evidence & set(sessions[:most]))
        found[f"recall_any@{most}"] = float(hits > 0)
        found[f"recall_all@{most}"] = float(hits == len(evidence))
    # The official formula gives the first two places the same weight.
    gain = lambda places: sum(1.0 if place == 0 else 1 / math.log2(place + 1) for place in places)
    best = gain(range(min(len(evidence), 10)))
    found["ndcg@10"] = gain(place for place, name in enumerate(sessions[:10]) if name in evidence) / best
    return found


def interval(values: list[float], seed: int) -> list[float]:
    """The middle 95% of the means of random samples of the same size."""
    chance = random.Random(seed)
    means = sorted(fmean(chance.choices(values, k=len(values))) for _ in range(RESAMPLES))
    return [means[int(RESAMPLES * 0.025)], means[int(RESAMPLES * 0.975) - 1]]


def summary(records: list[dict], keys: dict[str, Key], seed: int) -> dict:
    """Of one way to answer. Every question counts, also those that failed."""
    if sorted(record["question_id"] for record in records) != sorted(keys):
        raise ValueError("the records do not hold each question exactly once")
    correct = {record["question_id"]: float(record["correct"]) for record in records}
    share = lambda ids: {"questions": len(ids), "accuracy": fmean(correct[each] for each in ids) if ids else None}
    kinds = {kind: share([each for each, key in keys.items() if key.kind == kind]) for kind in TYPES}
    present = [kind["accuracy"] for kind in kinds.values() if kind["questions"]]
    ranks = [
        ranking(record["sessions"], keys[record["question_id"]].evidence) for record in records
        if record["sessions"] is not None and not keys[record["question_id"]].has_no_answer
    ]
    return {
        **share(list(keys)),
        # The order in which the answers came must not matter.
        "interval_95": interval([correct[each] for each in sorted(correct)], seed),
        "mean_of_types": fmean(present),
        "types": kinds,
        "without_answer": share([each for each, key in keys.items() if key.has_no_answer]),
        "failed": sum(record["error"] is not None for record in records),
        "retrieval": {name: fmean(rank[name] for rank in ranks) for name in ranks[0]} if ranks else None,
    }


def difference(first: list[dict], second: list[dict], seed: int) -> dict:
    """How much more often the second is right, on the same questions."""
    one, two = ({record["question_id"]: record["correct"] for record in each} for each in (first, second))
    values = [float(two[each]) - float(one[each]) for each in sorted(one)]
    return {
        "difference": fmean(values), "interval_95": interval(values, seed),
        "only_first": values.count(-1.0), "only_second": values.count(1.0),
    }

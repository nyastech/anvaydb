"""Made-up histories, and stand-ins for the models. They test the harness, not AnvayDB."""

import json
import math
import random
import re
import threading
import zlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from dataset import TYPES

DIMENSION = 64
THINGS = ("bicycle", "violin", "garden", "kettle", "passport", "camera", "library", "sailboat", "piano", "tent")
COLORS = ("amber", "violet", "scarlet", "indigo", "olive", "crimson", "teal", "ivory", "copper", "maroon")
CHAT = "We talked about the weather, a recipe for soup, and the plans for a weekend in the hills."
UNKNOWN = "That is not known."


def make(count: int, sessions: int, seed: int) -> list[dict]:
    """As many of each type as of those without an answer."""
    chance, kinds = random.Random(seed), (*TYPES, "none")
    return [_item(number, kinds[number % len(kinds)], sessions, chance) for number in range(count)]


def _item(number: int, kind: str, sessions: int, chance: random.Random) -> dict:
    thing, other = chance.sample(THINGS, 2)
    values = [f"{color}-{chance.randrange(1000, 9999)}" for color in chance.sample(COLORS, 2)]
    fact = lambda name, value: f"By the way, the code of my {name} is {value}."
    question, answer = f"What is the code of my {thing}?", values[0]
    facts = [fact(thing, values[0])]
    if kind == "multi-session":
        question, answer = f"What are the codes of my {thing} and my {other}?", " and ".join(values)
        facts.append(fact(other, values[1]))
    elif kind == "knowledge-update":
        answer = values[1]
        facts.append(fact(thing, values[1]))
    elif kind == "temporal-reasoning":
        question = f"What was the first code of my {thing}?"
        facts.append(fact(thing, values[1]))
    elif kind == "none":
        question, answer = f"What is the code of my {other}?", f"The user never gave the code of the {other}."
    places = sorted(chance.sample(range(sessions), len(facts)))
    talks, ids = [], []
    for place in range(sessions):
        turns = [{"role": role, "content": f"{CHAT} ({number}, {place})"} for role in ("user", "assistant")]
        # Has all words of the question and no answer, so that a search does not always find that.
        if chance.random() < 0.15:
            turns.append({"role": "user", "content": f"What is the code of my {thing}? I forgot the code."})
        ids.append(f"filler_{number}_{place}")
        if place in places:
            ids[-1] = f"answer_{number}_{place}"
            role = "assistant" if kind == "single-session-assistant" else "user"
            turns.append({"role": role, "content": facts[places.index(place)], "has_answer": True})
        talks.append(turns)
    return {
        "question_id": f"made_up_{number}" + ("_abs" if kind == "none" else ""),
        "question_type": "single-session-user" if kind == "none" else kind,
        "question": question, "answer": answer, "question_date": "2023/06/30 (Fri) 09:00",
        "haystack_session_ids": ids, "haystack_dates": [f"2023/05/{place + 1:02} 10:00" for place in range(sessions)],
        "haystack_sessions": talks, "answer_session_ids": [name for name in ids if name.startswith("answer_")],
    }


def read(prompt: str) -> str:
    """Answers from the records alone, by the time that each has."""
    if "Records:\n" not in prompt:
        return "Yes."
    records, question = prompt.split("Records:\n")[1].split("\n\nToday is ")
    question = question.split("Question: ")[1]
    known: dict[str, list] = {}
    for time, thing, value in re.findall(r"^\[(.{16})\].* code of my (\w+) is ([\w-]+)\.$", records, re.MULTILINE):
        known.setdefault(thing, []).append((time, value))
    asked = [sorted(known.get(thing, [])) for thing in re.findall(r"my (\w+)", question)]
    if not all(asked):
        return UNKNOWN
    return " and ".join(values[0 if "first" in question else -1][1] for values in asked)


def judge(prompt: str) -> str:
    response = prompt.split("\n\nModel Response: ")[1].split("\n\n")[0]
    if "\n\nExplanation: " in prompt:
        return "Yes." if response == UNKNOWN else "No."
    answer = re.search(r"\n\n(?:Correct Answer|Rubric): (.*)", prompt)[1]
    return "Yes." if response == answer else "No."


def embed(text: str) -> list[float]:
    """Texts are as similar as they have words in common."""
    vector = [0.0] * DIMENSION
    for word in re.findall(r"\w+", text.lower()):
        vector[zlib.crc32(word.encode()) % DIMENSION] += 1.0
    vector[0] += 0.01
    length = math.sqrt(sum(value * value for value in vector))
    return [value / length for value in vector]


class Models:
    """All three on one address. `prompts` has what each was sent. `behave`, if it is set, gets the
    model and the number of its call, and can give a status and a text instead. It also gets the texts to embed, and
    can take its time."""

    def __init__(self, behave=None):
        self.prompts: dict[str, list[str]] = {"reader": [], "judge": [], "embedding": []}
        # The names of the models, in the order of the calls.
        self.order: list[str] = []
        self.embedded = 0
        self.behave, self.lock = behave, threading.Lock()
        outer = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                status, reply = outer.reply(body)
                content = json.dumps(reply).encode()
                try:
                    self.send_response(status)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(content)))
                    self.end_headers()
                    self.wfile.write(content)
                except OSError:
                    # A client that waits for less than the reply takes is part of the tests.
                    self.close_connection = True

            def log_message(self, *_):
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        threading.Thread(target=self.server.serve_forever, args=(0.01,), daemon=True).start()
        self.url = f"http://127.0.0.1:{self.server.server_port}/v1"

    def reply(self, body: dict) -> tuple[int, dict]:
        if "input" in body:
            texts = [body["input"]] if isinstance(body["input"], str) else body["input"]
            with self.lock:
                self.prompts["embedding"] += texts
                self.embedded += 1
            if self.behave:
                self.behave("embedding", texts)
            return 200, {"data": [{"index": place, "embedding": embed(text)} for place, text in enumerate(texts)],
                         "usage": {"prompt_tokens": sum(map(len, texts)) // 4}}
        name, prompt = body["model"].split("/")[-1], body["messages"][0]["content"]
        name = "reader" if name == "reader" else "judge"
        with self.lock:
            self.prompts[name].append(prompt)
            self.order.append(name)
            number = len(self.prompts[name])
        status, text = self.behave and self.behave(name, number) or (200, None)
        text = {"reader": read, "judge": judge}[name](prompt) if text is None else text
        usage = {"prompt_tokens": len(prompt) // 4, "completion_tokens": len(text) // 4 + 1}
        return status, {"choices": [{"message": {"content": text}}], "usage": usage, "model": body["model"]}

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()


def config(url: str, backends: list[str], **changes) -> dict:
    model = {
        "url": f"{url}/chat/completions", "key_env": None, "timeout_s": 10, "tries": 2, "pause_s": 0.01,
        "max_output_tokens": 100, "options": {"temperature": 0}, "usd_per_million_tokens": {"input": 1, "output": 4},
    }
    embedding = {
        "url": f"{url}/embeddings", "model": "stand-in", "dimension": DIMENSION, "key_env": None,
        "usd_per_million_tokens": 0.1,
    }
    return {
        "seed": 1, "backends": backends, "workers": 4, "limits": {"events": 50, "context_bytes": 16384},
        "embedding": embedding if "hybrid" in backends else None,
        "reader": model | {"model": "stand-in/reader"}, "judge": model | {"model": "stand-in/judge"},
        "judge_again": 10, "usd_limit": 100,
    } | changes

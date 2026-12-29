"""One history in one AnvayDB server of its own."""

import secrets
import subprocess
import sys
import tempfile
import threading
import time
from dataclasses import dataclass, field
from pathlib import Path

from dataset import History
from models import Gateway, Meter

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "sdk/python/src"))
import anvaydb  # noqa: E402
from anvaydb import AnvayError, Client, Pack, Unavailable  # noqa: E402

# The demo profile gives access to this scope only. Histories are kept apart by a store for each.
SCOPE = "org:demo/dept:sales/agent:prospector"
START_SECONDS, INDEX_SECONDS = 60, 600
# The server waits 800 ms for the vector of a question, and then searches by words alone.
RECALL_TRIES = 8
# It waits 30 s for those of many events. A call that took less than these had to be good enough.
QUESTION_SECONDS, BATCH_SECONDS = 0.5, 29
# What `as_line` and the end of the line add to a text.
LINE_BYTES = len("[2023-05-20 02:21] \n")


class MemoryFailed(Exception):
    """AnvayDB refused something, was too slow or ended. The question counts as wrong."""


class SetupFailed(Exception):
    """The server did not start, or its embedding model does not work. That says nothing about the question,
    so the run stops."""


@dataclass(frozen=True)
class Found:
    #: What the reader gets, best first.
    context: str = ""
    #: Sessions of the events that were found, best first, each once.
    sessions: tuple[str, ...] = ()
    figures: dict = field(default_factory=dict)


def as_line(time: str, role_and_text: str) -> str:
    return f"[{time[:16].replace('T', ' ')}] {role_and_text}"


class Server:
    def __init__(self, binary: Path, folder: Path, embedding: Meter | None):
        self.token = secrets.token_hex(32)
        command = [binary, "serve", "--data-dir", folder / "data", "--profile", "demo", "--listen", "127.0.0.1:0"]
        if embedding:
            command += ["--embedding-url", embedding.url]
            for name in ("model", "dimension"):
                command += [f"--embedding-{name}", str(embedding.config[name])]
        # Nothing else, since the keys of the models are in the environment too.
        env = {"ANVAY_DEMO_TOKEN": self.token} | ({"ANVAY_EMBEDDING_KEY": embedding.token} if embedding else {})
        self.process = subprocess.Popen(
            command, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, env=env,
            # Ctrl-C is for the harness, which stops the server itself.
            start_new_session=True,
        )
        limit = threading.Timer(START_SECONDS, self.process.kill)
        limit.start()
        line = self.process.stdout.readline()
        limit.cancel()
        if not line.startswith("listening on "):
            self.stop()
            raise SetupFailed("the server did not start")
        self.base = line.strip().removeprefix("listening on ")

    def stop(self) -> None:
        self.process.kill()
        self.process.wait()
        self.process.stdout.close()


def ingest(client: Client, history: History) -> tuple[dict[str, str], float]:
    """Stores each turn as an event, in the order of time, and waits until all can be found."""
    sessions, started = {}, time.monotonic()
    for session in history.sessions:
        for number, (at, role, content) in enumerate(session.turns):
            captured = client.capture(
                SCOPE, text=f"{role}: {content}", observed_at=at, labels=[f"conversation:{session.label}"],
                idempotency_key=f"{session.label}-{number}", timeout=60,
            )
            sessions[captured.event_id] = session.label
    return sessions, time.monotonic() - started


def wait_until_found(client: Client, embedding: Meter | None) -> float:
    """The question is asked only once the search has every event, and every vector if there are any."""
    started, state, semantic = time.monotonic(), "no answer", "ok" if embedding else "off"
    failure: type[Exception] = MemoryFailed
    while time.monotonic() - started < INDEX_SECONDS:
        if embedding:
            embedding.check()
        try:
            pack = client.recall(SCOPE, "ready", include=["events"], limits={"events": 1}, timeout=60)
        except Unavailable as error:
            # It says itself that it is not ready. No answer at all is a failure, which nothing makes good.
            state, failure = repr(error), MemoryFailed
        else:
            if pack.up_to_date and pack.semantic == semantic:
                return time.monotonic() - started
            state = f"up to date: {pack.up_to_date}, vectors: {pack.semantic}"
            # The words are AnvayDB's own work. The vectors need the embedding model.
            is_model = pack.up_to_date and embedding and embedding.delivered(BATCH_SECONDS) is False
            failure = SetupFailed if is_model else MemoryFailed
        time.sleep(0.05)
    raise failure(f"the search did not catch up: {state}")


def ask(client: Client, question: str, limits: dict, embedding: Meter | None) -> tuple[Pack, dict]:
    """Words alone must not pass for a search by meaning, so if the model is slow or fails, it is asked again."""
    began = time.monotonic()
    for number in range(1, RECALL_TRIES + 1):
        started = time.monotonic()
        pack = client.recall(
            SCOPE, question, include=["events"], limits={"events": limits["events"]},
            max_text_bytes=limits["context_bytes"] - limits["events"] * LINE_BYTES, timeout=60,
        )
        took = time.monotonic() - started
        if pack.semantic == ("ok" if embedding else "off"):
            return pack, {"recall_ms": round(took * 1000, 3), "recall_tries": number}
        if not embedding or embedding.delivered(QUESTION_SECONDS, started):
            break
        embedding.check()
        time.sleep(0.2 * number)
    worked = embedding.delivered(QUESTION_SECONDS, began) if embedding else None
    if embedding and worked is None:
        # The server did not even try, which it may owe to an earlier failure.
        worked = embedding.delivered(BATCH_SECONDS)
    raise (SetupFailed if worked is False else MemoryFailed)(f"the search by meaning was {pack.semantic}, {number} times")


def recall(history: History, binary: Path, gateway: Gateway | None, limits: dict, client_class=Client) -> Found:
    with tempfile.TemporaryDirectory(prefix="anvay-eval-") as folder:
        embedding = gateway.meter() if gateway else None
        server = Server(binary, Path(folder), embedding)
        try:
            client = client_class(server.base, server.token)
            sessions, stored = ingest(client, history)
            waited = wait_until_found(client, embedding)
            pack, asked = ask(client, history.question, limits, embedding)
            if any(event.id not in sessions for event in pack.events):
                raise MemoryFailed("it found an event that was never stored")
        except AnvayError as error:
            ended = server.process.poll()
            raise MemoryFailed(repr(error) if ended is None else f"the server ended with {ended}") from error
        finally:
            server.stop()
    context = "\n".join(as_line(event.observed_at, event.text) for event in pack.events)
    figures = {
        "events_stored": len(sessions), "events_found": len(pack.events), "context_bytes": len(context.encode()),
        "ingest_s": round(stored, 3), "index_wait_s": round(waited, 3),
    } | asked
    return Found(context, tuple(dict.fromkeys(sessions[event.id] for event in pack.events)), figures)


def full_history(history: History) -> Found:
    lines = [as_line(at.isoformat(), f"{role}: {text}") for each in history.sessions for at, role, text in each.turns]
    context = "\n".join(lines)
    return Found(context, tuple(each.label for each in history.sessions), {"context_bytes": len(context.encode())})

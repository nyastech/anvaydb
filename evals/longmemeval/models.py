"""Calls of the reader and the judge, within a spending limit."""

import array
import contextlib
import http.client
import json
import math
import os
import secrets
import socket
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from collections.abc import Iterable, Iterator
from dataclasses import dataclass
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


# Others could cost more than is set aside for a call, such as tools, more replies or a faster service.
OPTIONS = {"temperature", "top_p", "seed", "reasoning_effort"}
LIMIT_FIELDS = {"max_tokens", "max_completion_tokens"}
LONGEST_PAUSE = 120
# The server waits 0.8 s for the vector of a question, and 30 s for those of events. A call that took less than these
# was in time for it.
QUESTION_SECONDS, BATCH_SECONDS = 0.5, 29
# The server sends no more of a text, and no space around it. Python would remove a few other characters too.
TEXT_BYTES = 8192
SPACES = "\t\n\v\f\r \x85\xa0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000"


class ModelFailed(Exception):
    """The model is out of order. That says nothing about the question, so the run stops."""


class NoAnswer(Exception):
    """The model works, but gave no answer to this question."""


def as_sent(text: str) -> str:
    """What the server asks the embedding model for."""
    return text.strip(SPACES).encode()[:TEXT_BYTES].decode(errors="ignore")


class _Fields(dict):
    """An object of a reply. The server refuses a field that it reads if it is there twice."""

    def __init__(self, pairs: list[tuple[str, object]]):
        super().__init__(pairs)
        self.names = [name for name, _ in pairs]

    def __getitem__(self, name: str) -> object:
        if self.names.count(name) > 1:
            raise ValueError(f"{name} is given twice")
        return super().__getitem__(name)


def _refuse(constant: str) -> None:
    raise ValueError(f"{constant} is not JSON")


def as_read(content: bytes) -> object:
    """JSON by the rules of the server, where Python accepts more. For it, -0 is not a whole number."""
    whole = lambda digits: -0.0 if digits == "-0" else int(digits)
    return json.loads(content.decode(), object_pairs_hook=_Fields, parse_constant=_refuse, parse_int=whole)


def complete_lines(path: Path) -> list[dict]:
    """What was written. A line that was cut off has no end. It is dropped, so that nothing is added to it."""
    content = path.read_bytes() if path.exists() else b""
    *lines, rest = content.split(b"\n")
    if rest:
        # Only the end is touched, so that nothing before it can be lost now.
        with path.open("r+b") as file:
            file.truncate(len(content) - len(rest))
            os.fsync(file.fileno())
    return [json.loads(line) for line in lines]


class LimitReached(Exception):
    """The next call could cost more than is left."""


class Ledger:
    """What was spent. Each call is written down before it is made, with the most tokens it can have, and
    corrected afterwards. So one that was cut off counts in full when the run goes on. The file has
    tokens and no amounts, so that corrected prices also hold for what was spent before."""

    def __init__(self, path: Path, limit: float, prices: dict[str, tuple[float, float]]):
        self.path, self.limit, self.prices, self.lock = path, limit, prices, threading.Lock()
        self.calls: dict[int, tuple[str, float]] = {}
        for entry in complete_lines(path):
            self.calls[entry["call"]] = entry["purpose"], self.usd(entry["purpose"], *entry["tokens"])
        # Kept up to date, since there can be very many calls.
        self.total = self.exactly()

    def usd(self, purpose: str, tokens_in: int, tokens_out: int) -> float:
        price_in, price_out = self.prices[purpose]
        return (tokens_in * price_in + tokens_out * price_out) / 1e6

    def spent(self) -> float:
        return self.total

    def exactly(self) -> float:
        """The same for the same calls, in whatever order they were made."""
        return math.fsum(usd for _, usd in self.calls.values())

    def _write(self, call: int, purpose: str, tokens: tuple[int, int], **more) -> None:
        usd = self.usd(purpose, *tokens)
        self.total += usd - (self.calls[call][1] if call in self.calls else 0.0)
        self.calls[call] = purpose, usd
        with self.path.open("a") as file:
            file.write(json.dumps({"call": call, "purpose": purpose, "tokens": tokens} | more) + "\n")
            file.flush()
            os.fsync(file.fileno())

    def reserve(self, purpose: str, tokens_in: int, tokens_out: int = 0) -> int:
        with self.lock:
            usd = self.usd(purpose, tokens_in, tokens_out)
            if self.spent() + usd > self.limit:
                raise LimitReached(f"{self.spent():.4f} USD spent, up to {usd:.4f} more needed, limit {self.limit}")
            call = len(self.calls)
            self._write(call, purpose, (tokens_in, tokens_out))
            return call

    def settle(self, call: int, tokens_in: int, tokens_out: int, usage: dict) -> None:
        with self.lock:
            self._write(call, self.calls[call][0], (tokens_in, tokens_out), usage=usage)


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *_):
        return None


class _Watched:
    """Notes the sockets that it opens."""

    def __init__(self, connected: list, end: float):
        super().__init__()
        self.connected, self.end = connected, end

    def do_open(self, kind, request, **more):
        connected, end = self.connected, self.end

        class Noted(kind):
            def connect(self):
                super().connect()
                connected.append(self.sock)
                # Then nothing else would end it any more.
                if time.monotonic() >= end:
                    connected.remove(self.sock)
                    self.close()
                    raise TimeoutError("connecting took too long")

        return super().do_open(Noted, request, **more)


class _Http(_Watched, urllib.request.HTTPHandler):
    pass


class _Https(_Watched, urllib.request.HTTPSHandler):
    pass


def _end(connected: list) -> None:
    for each in connected:
        with contextlib.suppress(OSError):
            # Of the socket below, so that TLS does not first say goodbye.
            socket.socket.shutdown(each, socket.SHUT_RDWR)


class Endpoint:
    """Where a model is, and what it costs. The key goes nowhere else."""

    def __init__(self, purpose: str, config: dict, ledger: Ledger):
        url = urllib.parse.urlsplit(config["url"])
        if url.scheme != "https" and url.hostname not in ("127.0.0.1", "::1", "localhost"):
            raise ValueError(f"the {purpose} needs https, unless it is on this machine")
        self.purpose, self.config, self.ledger = purpose, config, ledger
        self.key = os.environ[config["key_env"]] if config.get("key_env") else None

    def send(self, body: bytes, timeout: float) -> bytes:
        headers = {"Content-Type": "application/json"} | ({"Authorization": f"Bearer {self.key}"} if self.key else {})
        request = urllib.request.Request(self.config["url"], body, headers)
        # A socket's own timeout starts again with each byte. So another thread ends it once all of the time is over.
        connected, end = [], time.monotonic() + timeout
        opener = urllib.request.build_opener(_NoRedirect, *(kind(connected, end) for kind in (_Http, _Https)))
        limit = threading.Timer(timeout, _end, (connected,))
        limit.daemon = True
        limit.start()
        try:
            with opener.open(request, timeout=timeout) as reply:
                content = reply.read()
        except (OSError, ValueError, http.client.HTTPException) as error:
            # Without a connection, it is not a late reply.
            if connected and time.monotonic() >= end:
                raise TimeoutError("the reply took too long") from error
            raise
        finally:
            limit.cancel()
        if time.monotonic() >= end:
            raise TimeoutError("the reply took too long")
        return content


@dataclass
class Call:
    """One request for vectors. It counts as failed until it is known to have worked."""

    started: float
    texts: frozenset[str]
    #: How long it may take.
    within: float
    #: How long it took and whether it worked, once it is over. One value, since another thread reads it.
    outcome: tuple[float, bool] | None = None


class Meter:
    """What one server asks of the embedding model, so that it can be told whose failure it is if vectors are
    missing. Its token is only for this server, so no other program of this machine can spend anything."""

    def __init__(self, gateway: "Gateway", questions: Iterable[str] = ()):
        self.url, self.config, self.check = gateway.url, gateway.config, gateway.check
        self.questions, self.token, self.calls = frozenset(map(as_sent, questions)), secrets.token_hex(32), []

    def begin(self, started: float, body: bytes) -> Call:
        try:
            texts = json.loads(body)["input"]
            texts = frozenset([texts] if isinstance(texts, str) else texts)
        except (ValueError, LookupError, TypeError):
            texts = frozenset()
        call = Call(started, texts, QUESTION_SECONDS if texts <= self.questions else BATCH_SECONDS)
        self.calls.append(call)
        return call

    def delivered(self, text: str | None = None, since: float = 0.0) -> bool | None:
        """Whether the newest call for this text worked in time, or for each text if none is given. A call that
        began only just now tells nothing yet."""
        judged, text = set(), None if text is None else as_sent(text)
        for call in reversed(self.calls):
            if call.started < since:
                break
            outcome = call.outcome
            if outcome is None and time.monotonic() - call.started <= call.within:
                continue
            took, worked = outcome or (math.inf, False)
            new = (call.texts if text is None else call.texts & {text}) - judged
            if new and not (worked and took <= call.within):
                return False
            judged |= new
        return True if judged else None


class Gateway(Endpoint):
    """The server sends its texts to be embedded here, so that each call is counted before it is made,
    also those that the server repeats."""

    SECONDS = 60

    def __init__(self, config: dict, ledger: Ledger):
        super().__init__("embedding", config, ledger)
        #: Why no call can succeed any more.
        self.problem: Exception | None = None
        self.meters: dict[bytes, Meter] = {}
        outer = self

        class Handler(BaseHTTPRequestHandler):
            # Closing waits for every request, also for one that never becomes complete.
            timeout = 10

            def do_POST(self):
                started = time.monotonic()
                meter = outer.meters.get(self.headers.get("Authorization", "").encode())
                size = int(self.headers.get("Content-Length", 0))
                body = self.rfile.read(size)
                status, content = 401, b"{}"
                if meter:
                    call = meter.begin(started, body)
                    status, content = outer.forward(body)
                    worked = status == 200 and outer.has_vectors(body, content)
                    call.outcome = time.monotonic() - started, worked
                try:
                    self.send_response(status)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(content)))
                    self.end_headers()
                    self.wfile.write(content)
                except OSError:
                    # The server waits for the vector of a question for less than a second.
                    self.close_connection = True

            def log_message(self, *_):
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        # Closing waits for the calls under way, or they would be written down after the report.
        self.server.daemon_threads = False
        self.url = f"http://127.0.0.1:{self.server.server_port}/v1/embeddings"
        threading.Thread(target=self.server.serve_forever, args=(0.05,), daemon=True).start()

    def forward(self, body: bytes) -> tuple[int, bytes]:
        try:
            # No token is shorter than a byte.
            call = self.ledger.reserve(self.purpose, len(body))
        except LimitReached as error:
            self.problem = error
            return 503, b"{}"
        try:
            content = self.send(body, self.SECONDS)
            usage = json.loads(content).get("usage")
        except urllib.error.HTTPError as error:
            if error.code in (401, 403, 404):
                self.problem = ModelFailed(f"embedding: status {error.code}")
            return error.code, b"{}"
        except (OSError, ValueError, AttributeError, http.client.HTTPException):
            return 503, b"{}"
        tokens = usage.get("prompt_tokens") if isinstance(usage, dict) else None
        if isinstance(tokens, int) and tokens >= 0:
            self.ledger.settle(call, tokens, 0, usage)
        return 200, content

    def has_vectors(self, body: bytes, content: bytes) -> bool:
        """Whether there is a usable one for each text, by the rules of the server."""
        try:
            texts, found = json.loads(body)["input"], as_read(content)["data"]
            count = 1 if isinstance(texts, str) else len(texts)
            if len(content) > count * self.config["dimension"] * 32 + 65536:
                return False
            places, vectors = [each["index"] for each in found], [each["embedding"] for each in found]
            # Python takes `true` and `1.0` for 1 too.
            if {*map(type, places)} - {int} or {type(number) for each in vectors for number in each} - {int, float}:
                return False
            return sorted(places) == list(range(count)) and all(
                len(each) == self.config["dimension"] and 0 < math.hypot(*array.array("f", each)) < math.inf
                for each in vectors
            )
        except (ValueError, LookupError, TypeError, OverflowError):
            return False

    @contextlib.contextmanager
    def meter(self, questions: Iterable[str] = ()) -> Iterator[Meter]:
        """For as long as its server runs, since it keeps all texts."""
        meter = Meter(self, questions)
        name = f"Bearer {meter.token}".encode()
        self.meters[name] = meter
        try:
            yield meter
        finally:
            del self.meters[name]

    def check(self) -> None:
        if self.problem:
            raise self.problem

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()


class Model(Endpoint):
    """An endpoint that accepts `POST /chat/completions`."""

    def __init__(self, purpose: str, config: dict, ledger: Ledger):
        super().__init__(purpose, config, ledger)
        if refused := config["options"].keys() - OPTIONS:
            raise ValueError(f"the options of the {purpose} can only be {sorted(OPTIONS)}, not {sorted(refused)}")
        self.limit_field = config.get("limit_field", "max_tokens")
        if self.limit_field not in LIMIT_FIELDS:
            raise ValueError(f"the limit_field of the {purpose} is one of {sorted(LIMIT_FIELDS)}")

    def _once(self, body: bytes) -> tuple[str, dict, str]:
        found = json.loads(self.send(body, self.config["timeout_s"]))
        return found["choices"][0]["message"]["content"] or "", found.get("usage") or {}, str(found.get("model"))

    def _refusal(self, status: int, is_probe: bool) -> Exception:
        """A prompt can be too long, for example. But a wrong setting is refused in the same way, for every prompt,
        and so is all once an account is closed. So a harmless one shows each time which it is."""
        failure = ModelFailed(f"{self.purpose}: status {status}")
        if is_probe:
            return failure
        try:
            self.ask("Say yes.", is_probe=True)
        except (ModelFailed, NoAnswer):
            return failure
        return NoAnswer(str(failure))

    def ask(self, prompt: str, is_probe: bool = False) -> tuple[str, str]:
        """The answer, and the model that says it gave it. Tries again after a failure, a few times. Each try counts in full."""
        output = self.config["max_output_tokens"]
        fields = {"model": self.config["model"], "messages": [{"role": "user", "content": prompt}]}
        body = json.dumps(fields | {self.limit_field: output} | self.config["options"]).encode()
        # No token is shorter than a byte, so this is more than any prompt can cost.
        failure, pause = ModelFailed("never tried"), 0.0
        for attempt in range(self.config["tries"]):
            if attempt:
                time.sleep(max(pause, self.config["pause_s"] * 2 ** (attempt - 1)))
            call = self.ledger.reserve(self.purpose, len(body) + 100, output)
            try:
                text, usage, model = self._once(body)
            except urllib.error.HTTPError as error:
                # Such as a prompt that is too long. A refused key or model stays refused for all.
                if error.code in (400, 413, 422):
                    raise self._refusal(error.code, is_probe) from error
                failure = ModelFailed(f"{self.purpose}: status {error.code}")
                if error.code < 500 and error.code not in (408, 429):
                    break
                wanted = error.headers.get("Retry-After", "")
                pause = min(float(wanted), LONGEST_PAUSE) if wanted.isdecimal() else 0.0
            except (OSError, ValueError, LookupError, TypeError, http.client.HTTPException) as error:
                # Connected, but no reply in time. Without a connection it is a `URLError`.
                late = isinstance(error, TimeoutError)
                failure = (NoAnswer if late else ModelFailed)(f"{self.purpose}: {'too late' if late else repr(error)}")
            else:
                counts = usage.get("prompt_tokens"), usage.get("completion_tokens")
                if all(isinstance(count, int) and count >= 0 for count in counts):
                    self.ledger.settle(call, *counts, usage)
                return text.strip(), model
        raise failure

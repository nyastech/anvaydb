"""Calls of the reader and the judge, within a spending limit."""

import json
import os
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path


class ModelFailed(Exception):
    """No usable reply, also after trying again."""


class LimitReached(Exception):
    """The next call could cost more than is left."""


class Ledger:
    """What was spent. Each call is written down before it is made, at the most it can cost, and
    corrected afterwards. So one that was cut off counts in full when the run goes on."""

    def __init__(self, path: Path, limit: float):
        self.path, self.limit, self.lock = path, limit, threading.Lock()
        self.calls: dict[int, float] = {}
        for line in path.read_text().splitlines() if path.exists() else ():
            entry = json.loads(line)
            self.calls[entry["call"]] = entry["usd"]

    def spent(self) -> float:
        return sum(self.calls.values())

    def _write(self, call: int, usd: float, **more) -> None:
        self.calls[call] = usd
        with self.path.open("a") as file:
            file.write(json.dumps({"call": call, "usd": usd} | more) + "\n")
            file.flush()
            os.fsync(file.fileno())

    def reserve(self, usd: float, purpose: str) -> int:
        with self.lock:
            if self.spent() + usd > self.limit:
                raise LimitReached(f"{self.spent():.4f} USD spent, up to {usd:.4f} more needed, limit {self.limit}")
            call = len(self.calls)
            self._write(call, usd, purpose=purpose)
            return call

    def settle(self, call: int, usd: float, usage: dict) -> None:
        with self.lock:
            self._write(call, usd, usage=usage)


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *_):
        return None


class Model:
    """An endpoint that accepts `POST /chat/completions`."""

    def __init__(self, purpose: str, config: dict, ledger: Ledger):
        url = urllib.parse.urlsplit(config["url"])
        if url.scheme != "https" and url.hostname not in ("127.0.0.1", "::1", "localhost"):
            raise ValueError(f"the {purpose} needs https, unless it is on this machine")
        self.purpose, self.config, self.ledger = purpose, config, ledger
        self.key = os.environ[config["key_env"]] if config.get("key_env") else None
        self.opener = urllib.request.build_opener(_NoRedirect)

    def _cost(self, tokens_in: int, tokens_out: int) -> float:
        prices = self.config["usd_per_million_tokens"]
        return (tokens_in * prices["input"] + tokens_out * prices["output"]) / 1e6

    def _once(self, body: bytes) -> tuple[str, dict]:
        headers = {"Content-Type": "application/json"} | ({"Authorization": f"Bearer {self.key}"} if self.key else {})
        request = urllib.request.Request(self.config["url"], body, headers)
        with self.opener.open(request, timeout=self.config["timeout_s"]) as reply:
            found = json.load(reply)
        return found["choices"][0]["message"]["content"] or "", found.get("usage") or {}

    def ask(self, prompt: str) -> str:
        """Tries again after a failure, a few times. Each try is paid for."""
        output = self.config["max_output_tokens"]
        fields = {"model": self.config["model"], "messages": [{"role": "user", "content": prompt}]}
        body = json.dumps(fields | {self.config.get("limit_field", "max_tokens"): output} | self.config["options"]).encode()
        # No token is shorter than a byte, so this is more than any prompt can cost.
        most, reason = self._cost(len(prompt.encode()) + 100, output), "never tried"
        for attempt in range(self.config["tries"]):
            if attempt:
                time.sleep(self.config["pause_s"] * 2 ** (attempt - 1))
            call = self.ledger.reserve(most, self.purpose)
            try:
                text, usage = self._once(body)
            except urllib.error.HTTPError as error:
                reason = f"status {error.code}"
                # A refused key or model stays refused.
                if error.code < 500 and error.code not in (408, 429):
                    break
            except (OSError, ValueError, LookupError, TypeError) as error:
                reason = type(error).__name__
            else:
                counts = usage.get("prompt_tokens"), usage.get("completion_tokens")
                known = all(isinstance(count, int) and count >= 0 for count in counts)
                self.ledger.settle(call, self._cost(*counts) if known else most, usage)
                return text.strip()
        raise ModelFailed(f"{self.purpose}: {reason}")

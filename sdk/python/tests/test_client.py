"""Runs against a real server (ANVAY_URL, ANVAY_TOKEN and ANVAY_SCOPE) and, for
answers that a healthy server does not give, against stand-ins."""

import json
import os
import socket
import threading
import time
import unittest
import unittest.mock
from contextlib import contextmanager
from datetime import datetime, timezone

import anvaydb
from anvaydb import Client

SCOPE = os.environ["ANVAY_SCOPE"]
OBSERVED = "2026-12-23T06:00:00Z"


@contextmanager
def stand_in(answer):
    """Calls answer(connection) for every connection, after reading its request."""
    listener = socket.create_server(("127.0.0.1", 0))

    def run():
        while True:
            try:
                connection, _ = listener.accept()
            except OSError:
                return
            with connection:
                connection.recv(65536)
                try:
                    answer(connection)
                except OSError:
                    pass

    thread = threading.Thread(target=run, daemon=True)
    thread.start()
    try:
        yield f"http://127.0.0.1:{listener.getsockname()[1]}"
    finally:
        listener.close()


def reply(status, body):
    raw = body if isinstance(body, bytes) else json.dumps(body).encode()
    head = f"HTTP/1.1 {status} X\r\nContent-Length: {len(raw)}\r\n\r\n"
    return lambda connection: connection.sendall(head.encode() + raw)


class RealServer(unittest.TestCase):
    def setUp(self):
        self.client = Client(os.environ["ANVAY_URL"], os.environ["ANVAY_TOKEN"])

    def capture(self, key, **content):
        return self.client.capture(SCOPE, observed_at=OBSERVED, idempotency_key=key, **content)

    def test_batches(self):
        first = self.capture("sdk-batch", text="Rejected quagga")
        self.client.wait_until_indexed(first.event_id)
        packs = self.client.recall_batch([SCOPE, "org:demo/ws:unknown"], "quagga")
        self.assertEqual(list(packs), [SCOPE, "org:demo/ws:unknown"])
        self.assertIsNone(packs["org:demo/ws:unknown"])
        self.assertEqual([event.id for event in packs[SCOPE].events], [first.event_id])
        self.assertEqual(packs[SCOPE].semantic, "off")
        with self.assertRaises(anvaydb.AccessDenied):
            self.client.recall_batch(["org:demo/ws:unknown"], "quagga")
        for wrong in ([], [SCOPE, SCOPE], [f"org:demo/ws:{n}" for n in range(8)]):
            with self.assertRaises(anvaydb.InvalidRequest):
                self.client.recall_batch(wrong, "quagga")

    def test_facts(self):
        def ask(**times):
            claims = self.client.ask(SCOPE, "sdk campaign", "budget", **times).claims
            return [version.value for claim in claims for version in claim.versions]

        source = self.capture("sdk-fact", text="the budget was approved").event_id
        first = self.client.record_fact(
            SCOPE, "sdk campaign", "budget", 500_000, verified=True, sources=[source],
            valid_from=datetime(2026, 1, 1, tzinfo=timezone.utc), idempotency_key="sdk-first",
        )
        change = {"based_on": first.revision, "valid_from": "2026-02-01T00:00:00Z"}
        second = self.client.correct_fact(SCOPE, "sdk campaign", "budget", 800_000, **change)
        self.assertEqual((first.revision, second.revision, second.replayed), (1, 2, False))
        self.assertEqual(ask(valid_at="2026-02-05T00:00:00Z", known_at=first.recorded_at), [500_000])
        self.assertEqual(ask(valid_at="2026-02-05T00:00:00Z", known_at=second.recorded_at), [800_000])
        self.assertEqual(ask(valid_at="2026-01-20T00:00:00Z"), [500_000])
        with self.assertRaises(anvaydb.Conflict) as caught:
            self.client.correct_fact(SCOPE, "sdk campaign", "budget", 1, **change)
        self.assertEqual((caught.exception.code, caught.exception.revision), ("FACT_CHANGED", 2))
        with self.assertRaises(anvaydb.Conflict) as caught:
            self.client.record_fact(
                SCOPE, "sdk campaign", "budget", 1, verified=True, valid_from="2026-03-01T00:00:00Z"
            )
        self.assertEqual((caught.exception.code, caught.exception.revision), ("FACT_CONFLICT", 2))
        old = self.client.ask(SCOPE, "sdk campaign", valid_at="2026-01-20T00:00:00Z").claims[0]
        self.assertEqual((old.versions[0].sources, old.cardinality), ((source,), "one"))
        deadline = time.monotonic() + 15
        while not (facts := self.client.recall(SCOPE, "campaign 800000").facts):
            self.assertLess(time.monotonic(), deadline)
            time.sleep(0.05)
        self.assertEqual((facts[0].version.value, facts[0].revision), (800_000, 2))
        with self.assertRaises(ValueError):
            self.client.correct_fact(SCOPE, "sdk campaign", "budget", None, **change)
        change["based_on"] = 2
        guess = self.client.record_fact(SCOPE, "sdk campaign", "budget", 7, valid_from="2026-01-01T00:00:00Z")
        self.assertIsNone(guess.revision)
        self.client.withdraw_fact(
            SCOPE, "sdk campaign", "budget", sources=[source], reason="cancelled", **change
        )
        self.assertEqual(ask(valid_at="2026-02-05T00:00:00Z"), [7])
        known = {"valid_at": "2026-02-05T00:00:00Z", "known_at": second.recorded_at}
        withdrawn = self.client.ask(SCOPE, "sdk campaign", "budget", **known)
        closed_by = withdrawn.claims[0].versions[0].closed_by
        self.assertEqual((closed_by.sources, closed_by.reason), ((source,), "cancelled"))
        self.assertEqual((withdrawn.more, withdrawn.unreadable), (False, False))

    def test_erasure(self):
        source = self.capture("sdk-erase", text="quokka").event_id
        self.client.record_fact(
            SCOPE, "sdk quokka", "colour", "red", valid_from="2026-01-01T00:00:00Z", sources=[source]
        )
        unknown = "01890a5d-ac96-774b-bcce-b302099a8057"
        erased = self.client.erase(SCOPE, [source, unknown])
        self.assertEqual((erased.erased, erased.not_found), (1, (unknown,)))
        with self.assertRaises(anvaydb.NotFound):
            self.client.event(source)
        self.assertEqual(self.client.ask(SCOPE, "sdk quokka").claims, ())
        with self.assertRaises(anvaydb.Conflict) as caught:
            self.capture("sdk-erase", text="quokka")
        self.assertEqual((caught.exception.code, caught.exception.existing_event_id), ("ERASED", None))
        self.client.wait_until_erased(erased, timeout=30)
        self.assertEqual(self.client.erasure(erased.erasures[0])["status"], "complete")
        self.assertEqual(self.client.erase(SCOPE, [source]).erasures, erased.erasures)
        with self.assertRaises(anvaydb.NotFound):
            self.client.erasure(unknown)
        with self.assertRaises(anvaydb.InvalidRequest):
            self.client.erase(SCOPE, [])
        with self.assertRaises(anvaydb.RequestTimeout):
            self.client.wait_until_erased(erased, timeout=0)

    def test_reviews(self):
        review = {"subject": "Directories", "decision": "reject", "campaign": {"country": "US"}}
        labels = ["run:sdk"]

        def send(**more):
            data = {"review": {**review, **more}}
            return self.client.capture(SCOPE, data=data, modality="feedback", labels=labels)

        nameless = send().review
        self.assertEqual((nameless.counts, nameless.belief_id), (False, None))
        self.assertIn("reviewer", nameless.reason)
        first, second = send(reviewer="user:asha"), send(reviewer="user:ben", decision="approve")
        third = send(reviewer="user:cleo")
        belief_id = first.review.belief_id
        self.assertTrue(first.review.counts)
        self.assertIsNone(self.capture("no-review", text="plain").review)
        self.client.wait_until_indexed(third.event_id)

        ask = {"include": ["beliefs", "episodes"], "limits": {"beliefs": 3, "episodes": 1}}
        pack = self.client.recall(SCOPE, "directories", campaign={"country": "us"}, **ask)
        (belief,), (episode,) = pack.beliefs, pack.episodes
        self.assertEqual((belief.id, belief.decision), (belief_id, "reject"))
        self.assertEqual((belief.approvals, belief.rejections), (1, 2))
        self.assertEqual(belief.approved_by, (second.event_id,))
        self.assertEqual(set(belief.rejected_by), {first.event_id, third.event_id})
        self.assertEqual((episode.id, episode.event_count), ("run:sdk", 4))
        self.assertLessEqual(episode.started_at, episode.ended_at)
        self.assertEqual((pack.events, pack.other_campaigns), ((), False))
        other = self.client.recall(SCOPE, "directories", **ask)
        self.assertEqual((other.beliefs, other.other_campaigns), ((), True))
        batch = self.client.recall_batch([SCOPE], "directories", campaign={"country": "us"})
        self.assertEqual(batch[SCOPE].beliefs[0].id, belief_id)
        self.assertEqual(len(self.client.belief(belief_id)["reviews"]), 3)

        policy = {
            "target": os.environ["ANVAY_POLICIES"],
            "subject": "list vendors",
            "predicate": "allowed",
            "value": False,
            "valid_from": OBSERVED,
            "reason": "They only resell.",
            "idempotency_key": "policy",
        }
        with self.assertRaises(anvaydb.AccessDenied):
            self.client.promote(belief_id, "reject", **policy)
        person = Client(os.environ["ANVAY_URL"], os.environ["ANVAY_PERSON_TOKEN"])
        with self.assertRaises(anvaydb.Conflict) as refused:
            person.promote(belief_id, "approve", **policy)
        self.assertEqual(refused.exception.code, "NO_MAJORITY")
        made = person.promote(belief_id, "reject", **policy)
        self.assertEqual((made.revision, made.replayed), (1, False))
        self.assertTrue(person.promote(belief_id, "reject", **policy).replayed)
        answer = person.ask(policy["target"], "list vendors")
        self.assertIs(answer.claims[0].versions[0].value, False)
        self.assertEqual(answer.claims[0].versions[0].sources, (made.event_id,))
        self.client.erase(SCOPE, [first.event_id, third.event_id])
        self.assertEqual(person.ask(policy["target"], "list vendors").claims, ())
        with self.assertRaises(anvaydb.NotFound):
            self.client.belief("00000000-0000-0000-0000-000000000000")

    def test_suggested_reviews(self):
        text = "Üblich: Please stop using them for US payroll."
        sent = self.capture("plain", text=text, modality="feedback")
        found = self.client.suggest_reviews(sent.event_id)
        self.assertEqual((found.model, found.left_out, found.truncated), ("stand-in", 0, False))
        (suggestion,) = found.suggestions
        self.assertEqual((suggestion.subject, suggestion.decision), ("company directories", "reject"))
        self.assertEqual(suggestion.campaign, {"country": "us", "product": "payroll"})
        self.assertEqual(text[suggestion.start : suggestion.end], suggestion.quote)
        other = self.capture("observed", text=text, modality="observation")
        with self.assertRaises(anvaydb.Conflict) as refused:
            self.client.suggest_reviews(other.event_id)
        self.assertEqual(refused.exception.code, "NOTHING_TO_SUGGEST")
        with self.assertRaises(anvaydb.NotFound):
            self.client.suggest_reviews("00000000-0000-0000-0000-000000000000")
        for status, code in ((501, "SUGGESTIONS_OFF"), (502, "MODEL_FAILED")):
            with stand_in(reply(status, {"error_code": code, "message": "m", "details": {}})) as base:
                with self.assertRaises(anvaydb.ApiError) as failed:
                    Client(base, "token").suggest_reviews(sent.event_id)
                self.assertEqual((failed.exception.status, failed.exception.code), (status, code))

    def test_missing_vectors_can_be_told_apart(self):
        for semantic in ("ok", "partial", "unavailable"):
            pack = {"layers": {}, "index": {"up_to_date": True}, "semantic": semantic}
            entry = pack | {"scope": SCOPE, "status": "ok"}
            with stand_in(reply(200, pack)) as base:
                self.assertEqual(Client(base, "token").recall(SCOPE, "x").semantic, semantic)
            with stand_in(reply(200, {"results": [entry]})) as base:
                packs = Client(base, "token").recall_batch([SCOPE], "x")
                self.assertEqual(packs[SCOPE].semantic, semantic)
        with stand_in(reply(503, {"error_code": "SERVER_BUSY", "message": "m", "details": {}})) as base:
            with self.assertRaises(anvaydb.Unavailable):
                Client(base, "token").recall_batch([SCOPE], "x")

    def test_capture_and_recall(self):
        self.assertTrue(self.client.ready())
        first = self.capture("sdk-1", text="Rejected zephyr: directory listing", labels=["review"])
        self.assertFalse(first.replayed)
        self.assertEqual(self.capture("sdk-1", text="Rejected zephyr: directory listing", labels=["review"]).event_id, first.event_id)
        self.client.wait_until_indexed(first.event_id)
        pack = self.client.recall(SCOPE, "zephyr", limits={"events": 3})
        self.assertEqual([event.id for event in pack.events], [first.event_id])
        event = pack.events[0]
        self.assertEqual((event.observed_at, event.labels, event.truncated), (OBSERVED, ("review",), False))
        self.assertEqual(set(pack.layers), set(anvaydb.LAYERS))
        cut = self.client.recall(SCOPE, "zephyr", include=["events"], max_text_bytes=8)
        self.assertEqual((cut.events[0].text, cut.events[0].truncated), ("Rejected", True))
        self.assertEqual(self.client.event(first.event_id)["content"]["kind"], "text")
        data = self.client.capture(SCOPE, data={"company": "Borealis"}, observed_at=datetime.now(timezone.utc))
        self.client.wait_until_indexed(data.event_id)
        self.assertEqual(self.client.recall(SCOPE, "borealis").events[0].text, "company: Borealis")

    def test_refusals_are_distinct(self):
        first = self.capture("sdk-2", text="one")
        with self.assertRaises(anvaydb.Conflict) as caught:
            self.capture("sdk-2", text="two")
        self.assertEqual(caught.exception.existing_event_id, first.event_id)
        for call in (
            lambda: self.client.recall("org:other", "one"),
            lambda: Client(os.environ["ANVAY_URL"], "wrong").recall(SCOPE, "one"),
        ):
            with self.assertRaises(anvaydb.AccessDenied):
                call()
        with self.assertRaises(anvaydb.NotFound):
            self.client.event("../admin/ready")
        with self.assertRaises(anvaydb.InvalidRequest):
            self.client.recall(SCOPE, "one", include=["secrets"])

    def test_a_timed_out_read_leaves_the_client_usable(self):
        started = time.monotonic()
        # Also far too short, but the request itself works.
        with self.assertRaises(anvaydb.RequestTimeout):
            self.client.recall(SCOPE, "one", timeout=0.000001)
        self.assertLess(time.monotonic() - started, 1)
        self.capture("sdk-3", text="after a timeout")


class StandIns(unittest.TestCase):
    def recall(self, base, timeout=0.5):
        return Client(base, "token").recall(SCOPE, "one", timeout=timeout)

    def test_unavailable(self):
        body = {"error_code": "INDEX_REBUILDING", "message": "m", "details": {}}
        with stand_in(reply(503, body)) as base, self.assertRaises(anvaydb.Unavailable) as caught:
            self.recall(base)
        self.assertEqual((caught.exception.status, caught.exception.code), (503, "INDEX_REBUILDING"))

    def test_a_server_from_before_search_by_meaning_is_understood(self):
        with stand_in(reply(200, {"layers": {}, "index": {"up_to_date": True}})) as base:
            pack = self.recall(base)
        self.assertEqual((pack.semantic, pack.facts, pack.more_facts), ("off", (), False))

    def test_answers_that_are_not_ours(self):
        for status, body in ((200, b"<html>"), (500, b"oops"), (302, b"{}"), (200, b"[]")):
            with stand_in(reply(status, body)) as base, self.assertRaises(anvaydb.ApiError) as caught:
                self.recall(base)
            self.assertEqual(caught.exception.status, status)

    def test_answers_that_lack_something_are_not_understood(self):
        day = "2026-01-01T00:00:00Z"
        claim = {"claims": [{"versions": [{"valid": None}]}], "more": False, "unreadable": False}
        calls = [
            ({}, lambda c: c.capture(SCOPE, text="a")),
            ({"layers": {"events": [1]}}, lambda c: c.recall(SCOPE, "one")),
            ({"results": [{}]}, lambda c: c.recall_batch([SCOPE], "one")),
            ({}, lambda c: c.record_fact(SCOPE, "a", "b", 1, valid_from=day)),
            ({}, lambda c: c.ask(SCOPE, "a")),
            (claim, lambda c: c.ask(SCOPE, "a")),
            ({"claims": 1}, lambda c: c.ask(SCOPE, "a")),
            ({}, lambda c: c.wait_until_indexed("a")),
        ]
        for body, call in calls:
            with self.subTest(body=body), stand_in(reply(200, body)) as base:
                with self.assertRaises(anvaydb.ApiError) as caught:
                    call(Client(base, "token"))
                self.assertEqual(caught.exception.status, 200)
        with stand_in(reply(200, {})) as base:
            self.assertFalse(Client(base, "token").ready())

    def test_slow_answers_time_out_as_a_whole(self):
        def silent(_connection):
            time.sleep(2)

        def dripping(connection):
            connection.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n")
            for _ in range(20):
                connection.sendall(b" ")
                time.sleep(0.1)

        def dripping_headers(connection):
            for byte in b"HTTP/1.1 200 OK\r\nX-Long: " + b"a" * 40:
                connection.sendall(bytes([byte]))
                time.sleep(0.05)

        for answer in (silent, dripping, dripping_headers):
            with stand_in(answer) as base:
                started = time.monotonic()
                with self.assertRaises(anvaydb.RequestTimeout):
                    self.recall(base)
                self.assertLess(time.monotonic() - started, 1)

    def test_a_refusal_before_the_request_was_read_is_understood(self):
        def refuse(connection):
            body = b'{"error_code": "UNAUTHENTICATED", "message": "m", "details": {}}'
            connection.sendall(b"HTTP/1.1 401 X\r\nContent-Length: %d\r\n\r\n" % len(body) + body)
            time.sleep(0.2)

        with stand_in(refuse) as base, self.assertRaises(anvaydb.AccessDenied):
            Client(base, "token").capture(SCOPE, text="a" * 20_000_000)

    def test_an_unsupported_kind_of_address_is_passed_over(self):
        body = {"layers": {}, "index": {"up_to_date": True}, "semantic": "off"}
        with stand_in(reply(200, body)) as base:
            good = ("127.0.0.1", int(base.rsplit(":", 1)[1]))
            found = [(255, socket.SOCK_STREAM, 0, "", good), (socket.AF_INET, socket.SOCK_STREAM, 6, "", good)]
            with unittest.mock.patch("socket.getaddrinfo", return_value=found):
                self.assertEqual(self.recall(base).events, ())

    def test_connecting_has_the_same_deadline_for_all_addresses(self):
        # Full, so that further connections wait without an answer.
        with socket.socket() as full:
            full.bind(("127.0.0.1", 0))
            full.listen(0)
            address = full.getsockname()
            waiting = [socket.socket() for _ in range(4)]
            for connection in waiting:
                connection.setblocking(False)
                connection.connect_ex(address)
            found = [(socket.AF_INET, socket.SOCK_STREAM, 6, "", address)] * 4
            started = time.monotonic()
            with unittest.mock.patch("socket.getaddrinfo", return_value=found):
                with self.assertRaises(anvaydb.RequestTimeout):
                    self.recall(f"http://127.0.0.1:{address[1]}")
            self.assertLess(time.monotonic() - started, 1)
            for connection in waiting:
                connection.close()

    def test_broken_connections(self):
        def broken(connection):
            connection.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n{}")

        for answer in (broken, lambda connection: None):
            with stand_in(answer) as base, self.assertRaises(anvaydb.ConnectionFailed):
                self.recall(base)
        listener = socket.create_server(("127.0.0.1", 0))
        port = listener.getsockname()[1]
        listener.close()
        with self.assertRaises(anvaydb.ConnectionFailed):
            self.recall(f"http://127.0.0.1:{port}")

    def test_misuse_is_refused_before_anything_is_sent(self):
        client = Client("http://127.0.0.1:1", "token")
        for call in (
            lambda: client.capture(SCOPE),
            lambda: client.capture(SCOPE, text="a", data={}),
            lambda: client.capture(SCOPE, text="a", idempotency_key="k"),
            lambda: client.capture(SCOPE, text="a", observed_at=datetime(2026, 1, 1)),
            lambda: client.capture(SCOPE, data=float("nan")),
            lambda: Client("ftp://host", "token"),
            lambda: Client("http://host", "a\r\nb"),
        ):
            with self.assertRaises(ValueError):
                call()
        self.assertNotIn("token", repr(client))


if __name__ == "__main__":
    unittest.main()

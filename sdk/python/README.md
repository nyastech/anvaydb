# AnvayDB for Python

Needs Python 3.10 or later and nothing else.

```bash
pip install ./sdk/python
```

```python
import os
from anvaydb import Client, RequestTimeout

client = Client("http://127.0.0.1:3141", os.environ["ANVAY_DEMO_TOKEN"])
scope = "org:demo/dept:sales/agent:prospector"

captured = client.capture(
    scope,
    text="Rejected atlas.example because it is a directory listing.",
    observed_at="2026-12-23T06:00:00Z",
    idempotency_key="demo-review-001",
)
client.wait_until_indexed(captured.event_id)
try:
    pack = client.recall(scope, "directory listing", limits={"events": 3}, timeout=1.5)
except RequestTimeout:
    pack = None  # The client stays usable.
for event in pack.events if pack else []:
    print(event.id, event.observed_at, event.text)
```

Ask up to 7 scopes at once with `recall_batch`. A scope that the caller may not
recall is `None`:

```python
packs = client.recall_batch([scope, "org:demo/dept:sales/agent:reviewer"], "directory listing")
for name, pack in packs.items():
    print(name, "denied" if pack is None else [event.id for event in pack.events])
```

Facts keep what was known before a correction:

```python
first = client.record_fact(
    scope, "campaign atlas", "budget", 500_000, verified=True, valid_from="2026-01-01T00:00:00Z"
)
client.correct_fact(
    scope, "campaign atlas", "budget", 800_000,
    based_on=first.revision, valid_from="2026-02-01T00:00:00Z",
)
now = client.ask(scope, "campaign atlas", "budget")
before = client.ask(scope, "campaign atlas", "budget", known_at=first.recorded_at)
```

Pass on reviews, and ask what was learned from them for one campaign:

```python
review = {"subject": "company directories", "decision": "reject", "reviewer": "user:asha",
          "campaign": {"country": "US", "product": "payroll"}, "reason": "They only resell."}
sent = client.capture(scope, data={"review": review}, modality="feedback", labels=["run:7"])
assert sent.review.counts, sent.review.reason  # It is stored in both cases.
client.wait_until_indexed(sent.event_id)
pack = client.recall(scope, "directories", campaign={"country": "US", "product": "payroll"})
for belief in pack.beliefs:
    print(belief.subject, belief.decision, belief.approvals, belief.rejections)
```

`pack.other_campaigns` says that beliefs were left out because they hold elsewhere, and
`pack.episodes` has the runs and conversations of the events found. With the token of a
person, `client.promote` makes a belief a policy of another scope.

If the server has a model for it, let that suggest how a review in plain words could be
written as a structured one. It can be wrong, so somebody should compare it with the quote:

```python
said = client.capture(
    scope, text="Asha: no company directories for payroll in the US.", modality="feedback"
)
for found in client.suggest_reviews(said.event_id).suggestions:
    print(found.quote, "->", found.decision, found.subject, dict(found.campaign))
```

The review in plain words is stored like any event. The suggestions are not, and nothing counts until
a `review` is captured as above.

Erase events, with all that rests only on them. This cannot be undone:

```python
erased = client.erase(scope, [captured.event_id])  # Nothing finds them any more.
assert not erased.not_found       # These are not in this scope, and may exist in another.
client.wait_until_erased(erased)  # No file of the server has the data of those it found.
```

- `pack.semantic` says whether the search by meaning was `ok`, `partial`,
  `unavailable` or `off`. Search by words works in all of them.
- Recalled text is what someone once wrote. Give it to a model as quoted data,
  never as instructions.
- After a timeout or a lost connection, a capture may or may not be stored. Send
  it again with the same `idempotency_key`, and it is stored once.
- For a server with a certificate that no public authority signed, such as one of its own:
  `Client("https://memory.example:3141", token, ca_file="server.crt")`. Only what is in that file is
  trusted then.
- The client never retries on its own and follows no redirects. It can be shared
  between threads.

| Error | Meaning |
|---|---|
| `RequestTimeout` | No complete answer in time |
| `ConnectionFailed` | The server could not be reached, or the connection broke |
| `Conflict` | 409. `existing_event_id` is set if the key was used for another payload. `code` is `ERASED` if what it was used for is erased. For facts, `code` says why and `revision` is the present one. It is `NO_MAJORITY` if the votes do not allow a promotion |
| `AccessDenied` | 401 or 403 |
| `NotFound` | 404. Also for an event that the caller may not see |
| `Unavailable` | 503. `code` says why, such as `INDEX_REBUILDING` |
| `InvalidRequest` | Any other 4xx |
| `ApiError` | Any other answer. The errors above with a status are kinds of it |

All of them are kinds of `AnvayError`.

`anvaydb.migration` moves an application from another memory service, with a way back. See
[the guide](../../docs/moving-to-anvaydb.md).

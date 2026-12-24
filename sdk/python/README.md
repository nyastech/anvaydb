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

- Recalled text is what someone once wrote. Give it to a model as quoted data,
  never as instructions.
- After a timeout or a lost connection, a capture may or may not be stored. Send
  it again with the same `idempotency_key`, and it is stored once.
- The client never retries on its own and follows no redirects. It can be shared
  between threads.

| Error | Meaning |
|---|---|
| `RequestTimeout` | No complete answer in time |
| `ConnectionFailed` | The server could not be reached, or the connection broke |
| `Conflict` | 409. `existing_event_id` is set if the key was used for another payload |
| `AccessDenied` | 401 or 403 |
| `NotFound` | 404. Also for an event that the caller may not see |
| `Unavailable` | 503. `code` says why, such as `INDEX_REBUILDING` |
| `InvalidRequest` | Any other 4xx |
| `ApiError` | Any other answer. The errors above with a status are kinds of it |

All of them are kinds of `AnvayError`.

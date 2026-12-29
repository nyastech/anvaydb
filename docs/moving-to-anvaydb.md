# Move from another memory service

This tells how an application moves its memory to AnvayDB without a pause, with a way back. The tools are in the Python client,
`anvaydb.migration`. They work for any service that you can write a small adapter for, such as CortexDB.

> **This was tested only with a stand-in for the other service** (V13b). It was not tried with CortexDB itself, with live
> traffic, or with real customers. The tools need a SQLite database in the application. For another database, `SCHEMA` and the
> queries in `_outbox.py` have to be adapted and tested, above all what two transactions at the same time do to the numbers.

## Before you begin
Find out, and write down:
- **May you copy the data?** Look at the contract, and ask each tenant. Nothing goes to a backend that is not enabled for the
  tenant. If AnvayDB has an embedding provider, that gets the texts too.
- **What history can you get?** An export is best. If there is none, take the records that your application has. **Search
  results are not an export,** since you never see what they leave out. Write down what is missing.
- **Which scope belongs to which?** One that is too wide shows data to the wrong people.

Set up AnvayDB as in [the example for one server](../deploy/single-host/README.md), with its backups.

## 1. Write the adapter
Write a class with the four methods of `anvaydb.migration.Backend` for the service that you leave. The most important one is
`store`: **it is called again if the first answer was lost, and must not store the event twice then.** AnvayDB has
`AnvayBackend`. Give its tokens `capture`, `lookup`, `recall` and `erase`.

## 2. Store in both
```python
import sqlite3
from anvaydb.migration import Outbox

connection = sqlite3.connect("app.db", timeout=10)
outbox = Outbox(connection)
outbox.create_tables()
outbox.enable("acme", "cortexdb", holds_history=True)
outbox.enable("acme", "anvaydb", holds_history=False)
outbox.start_reads("acme", "cortexdb")

with connection:  # One transaction: both are stored, or neither.
    connection.execute("INSERT INTO reviews (id, text) VALUES (?, ?)", (review_id, text))
    outbox.enqueue("acme", review_id, {
        "scope": "org:acme/dept:sales/agent:prospector", "text": text, "modality": "feedback",
        "observed_at": "2026-12-23T06:00:00Z", "labels": ["review"],
    })
```

To erase, call `outbox.erase("acme", review_id)` in the transaction that deletes the review. **From now on store and erase only
through the outbox,** or the two services drift apart. Keys and scopes stay in the outbox after an erasure, so put nothing
personal in them.

Run `deliver` again and again in a process of its own for each backend, with a connection of its own:

```python
while True:
    if not outbox.deliver("anvaydb", anvay_backend):
        time.sleep(1)
```

Run several for AnvayDB. An erasure counts only once the data is out of its files, and one worker waits for that. The time of
an attempt must stay below `lease_seconds`, 120 by default.

**Watch `outbox.status(tenant, backend)`:** `oldest_waiting_seconds` grows if a backend is down. `refused` counts what it will
never take. Look at `outbox.refused(...)`, then use `retry` once the reason is gone, or `skip` with a reason. A skipped event
is a gap that stays.

## 3. Add the history
Call `enqueue` for each old event, with its ID in the old service, so that it is not sent there again:

```python
outbox.enqueue("acme", old.key, event, stored={"cortexdb": old.id})
```

You can repeat this. An event that was erased meanwhile is not added again. At the end, say what could not be had:

```python
outbox.close_history("acme", gaps=["runs before May 2026"])
```

## 4. Check
```python
found = outbox.reconcile("acme", "anvaydb", anvay_backend, repair=True)
```

This reads each event back and compares it. `missing` are sent again with `repair`. Look into `different` and `left_over`
yourself. Then check again until `found.clean`. **It cannot find what the outbox does not know,** so compare the number of
reviews with your application too.

## 5. Compare the answers
Your application goes on with the answer of the old service. `Shadow` asks AnvayDB the same in the background:

```python
shadow = Shadow(lambda: sqlite3.connect("app.db", timeout=10), {"cortexdb": cortex_backend, "anvaydb": anvay_backend})
shadow.compare("acme", "cortexdb", "anvaydb", scope, query, found, took_ms)
```

`memory_comparisons` has for each: how much of the old answer the new one has too (`overlap`), hits that the tenant may not see
(`unauthorized`), hits that the outbox does not know (`unknown`), and the times and cost. It has no query and no text.

- **`unauthorized` must be 0.** One hit from another tenant or scope, or one that was erased, blocks the switch. If the service
  that serves the reads returns one, the reads of the tenant stop.
- A low `overlap` can be fine. Read some of the answers before you decide.

## 6. Switch one tenant
Begin with one that agreed and whose data is not sensitive. Ask `outbox.route(tenant)` before each read. `None` means that
reads are stopped, and then the application goes on without memory.

```python
outbox.switch_reads("acme", "anvaydb", reason="first tenant", comparisons=1000)
```

It refuses, and says why, unless everything has arrived, the history is closed, a clean check is less than an hour old, and
enough comparisons were made. Go on with other tenants after a quiet week. **Stop if data is missing without a reason, if a
tenant sees what it may not, or if AnvayDB stays slower than you allow.** Nothing measures the last one for you.

## Go back
Both services still get everything, so going back loses nothing:

```python
outbox.stop_reads("acme", reason="a wrong hit")  # At once, if data was shown to the wrong people.
outbox.reconcile("acme", "cortexdb", cortex_backend)
outbox.switch_reads("acme", "cortexdb", reason="back", comparisons=0)
```

It also refuses while the old service lacks something. After wrong hits, find the reason before any reads start again.

## Leave the old service
Do this once you will not go back, and after you tried an export of AnvayDB. Delete what the old service has of the tenant,
**since later erasures do not reach it any more.** Then:

```python
outbox.disable("acme", "cortexdb")
```

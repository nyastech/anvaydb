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
`store`: **it is called again if the first answer was lost, and must not store the event twice then.** `fetch` has to return all
that was stored, or everything counts as different.

AnvayDB has one, with a client for each tenant. The tokens need `capture`, `lookup`, `recall` and `erase`:

```python
anvay_backend = AnvayBackend({"acme": Client("http://127.0.0.1:3141", os.environ["ACME_ANVAY_TOKEN"])})
```

## 2. Store in both
```python
import sqlite3
from anvaydb.migration import Outbox

connection = sqlite3.connect("app.db", timeout=10)
outbox = Outbox(connection)

# Once, when you set this up:
outbox.create_tables()
outbox.enable("acme", "cortexdb", holds_history=True)
outbox.enable("acme", "anvaydb", holds_history=False)
outbox.start_reads("acme", "cortexdb")

# For each review:
with connection:  # One transaction: both are stored, or neither.
    connection.execute("INSERT INTO reviews (id, text) VALUES (?, ?)", (review_id, text))
    outbox.enqueue("acme", review_id, {
        "scope": "org:acme/dept:sales/agent:prospector", "text": text, "modality": "feedback",
        "observed_at": "2026-12-23T06:00:00Z", "labels": ["review"],
    })
```

To erase, call `outbox.erase("acme", review_id)` in the transaction that deletes the review. **From now on store and erase only
through the outbox,** or the two services drift apart. Keys and scopes stay in the outbox after an erasure, so put nothing
personal in them. What was erased is overwritten in the database file, but copies in a write-ahead log or in your backups stay
until those are replaced.

Run `deliver` again and again in a process of its own for each backend, with a connection of its own:

```python
while True:
    if not outbox.deliver("anvaydb", anvay_backend):
        time.sleep(1)
```

Run several for AnvayDB. An erasure counts only once the data is out of its files, and one worker waits for that.

**Give each request of your adapter a time limit well below `lease_seconds`,** 120 by default. If one takes longer, and its worker
then dies, a copy of an erased event can stay in the old service without a trace.

**Watch `outbox.status(tenant, backend)`:** `oldest_waiting_seconds` grows if a backend is down. `refused` counts what it will
never take. Look at `outbox.refused(...)`, then use `retry` once the reason is gone, or `skip` with a reason. A skipped event
is a gap that stays.

## 3. Add the history
Call `add_history` for each old event, with its ID in the old service, so that it is not sent there again:

```python
for old in history:
    with connection:
        outbox.add_history("acme", old.key, old.event, stored={"cortexdb": old.id})
```

`old.event` has the same form as above. **If you do not know the ID, give `None`.** The event is then sent there once more, and
your adapter has to find the one that is there by its key. Never use `enqueue` for history: an erasure could then miss it.

You can repeat this. An event that was erased meanwhile is not added again. At the
end, say what could not be had:

```python
outbox.close_history("acme", gaps=["runs before May 2026"])
```

## 4. Check
```python
found = outbox.reconcile("acme", "anvaydb", anvay_backend, repair=True)
```

This reads each event back and compares it. With `repair`, what is `missing` is sent again, and what is `left_over` after an
erasure is erased again. Let `deliver` do that, and check once more until `found.clean`. A problem counts until a check finds it
solved. Run one check at a time for each tenant and service: one that begins ends an earlier one with an error.

Look into `different` yourself. If the old service just keeps less than it got, `accept_differences` accepts all that the
check found, with a reason. **Events that you accept are never compared again.** **The check cannot find what the outbox does
not know,** so compare the number of reviews with your application too.

## 5. Compare the answers
Your application goes on with the answer of the old service. `Shadow` asks AnvayDB the same in the background:

```python
shadow = Shadow(lambda: sqlite3.connect("app.db", timeout=10), {"cortexdb": cortex_backend, "anvaydb": anvay_backend})
shadow.compare("acme", "cortexdb", "anvaydb", scope, query, found, limit=20, asked_at=asked_at, took_ms=took_ms)
```

`found` is the answer of the old service as a `Found`, `limit` is how many hits your application asked for, and `asked_at` is
`time.time()` from before that recall. If your application reads several scopes at once, name the others in `also_allowed`, or
their hits count as wrong.

`memory_comparisons` has for each: how much of the old answer the new one has too (`overlap`), hits that the tenant may not see
(`unauthorized`), hits that the outbox does not know (`unknown`, and `serving_unknown` for the old service), the times and
cost, and the kind of `error` if it failed. It has no query and no text.

- **`unauthorized` must be 0.** One hit from another tenant or scope, or one that was erased, blocks the switch. If the service
  that serves the reads returns one, the reads of the tenant stop. Once you have found the reason and removed it, call
  `outbox.resolve_wrong_hits(tenant, backend, reason=...)`.
- **`shadow.unchecked` must stay 0.** Otherwise some answers were not checked at all, such as because the database is too slow.
- **`serving_unknown` should be 0.** Otherwise the old service has history that you did not add. One can also be an event
  whose ID is still on the way.
- A low `overlap` can be fine. Read some of the answers before you decide. AnvayDB is only asked for `scope`, so a recall that
  read several scopes always has a low one. Compare recalls of one scope for this.

## 6. Switch one tenant
Begin with one that agreed and whose data is not sensitive. Ask `outbox.route(tenant)` before each read. `None` means that
reads are stopped, and then the application goes on without memory.

```python
outbox.switch_reads("acme", "anvaydb", reason="first tenant", comparisons=1000)
```

It refuses, and says why, unless everything has arrived, the history is closed, a clean check is less than an hour old, and
enough comparisons were made. **Nothing may be waiting at that moment,** so call it a few times if events keep coming. If it
says that the check left out events, they were on the way when it began: **check once more,** and then try again. What was
stored after the check began is not checked. If a check takes long, also give `check_age_seconds`: the hour counts from its
start. Go on with other tenants after a quiet week. **Stop if data is missing without a reason, if a tenant sees what it may
not, or if AnvayDB stays slower than you allow.** Nothing measures the last one for you.

Keep calling `compare` after the switch, with the names the other way round. **The first name has to be what `route` returned
for that read,** or a wrong hit is not noticed.

## Go back
Both services still get everything, so going back loses nothing:

```python
outbox.stop_reads("acme", reason="a wrong hit")  # At once, if data was shown to the wrong people.
outbox.reconcile("acme", "cortexdb", cortex_backend)  # After the switch, not from before.
outbox.switch_reads("acme", "cortexdb", reason="back", comparisons=0)
```

It also refuses while the old service lacks something. After wrong hits, find the reason before any reads start again.

## Leave the old service
Do this once you will not go back, and after you tried an export of AnvayDB:

```python
outbox.disable("acme", "cortexdb")
```

Wait for `lease_seconds`, since a request may still be under way. Then delete all that the old service has of the tenant.
**Later erasures do not reach it any more.**

# AnvayDB

An open-source database for AI agent memory, written in Rust. It will record
what happened, what an agent concluded, which evidence supports that, and when
the answer changed, in one process with no external database.

**Status: early development.** Today it stores events durably, suppresses
duplicate requests, enforces scoped access and processes events in background
jobs that survive crashes. It finds events by their words and, if you connect an
embedding provider, by their meaning, in up to seven scopes at once. It keeps what
was known before a correction, learns from structured reviews, erases events with
what rests on them, and makes backups that do not bring erased events back. A tenant
can be exported to plain files and imported elsewhere. The storage format may change
without migration.

## Try it

[docs/install.md](docs/install.md) installs a version from the
[releases](https://github.com/nyastech/anvaydb/releases), step by step.

To build it yourself with Docker:

```bash
export ANVAY_DEMO_TOKEN="$(openssl rand -hex 32)"
docker compose up --build --wait
```

Or from source:

```bash
./bolt setup
cargo build --release
export ANVAY_DEMO_TOKEN="$(openssl rand -hex 32)"
./target/release/anvaydb serve --data-dir ./demo-data --profile demo
```

The demo profile is for synthetic data only. Connections are not encrypted unless
you give the server a certificate with `--tls-cert` and `--tls-key`. Before opening
it to a network, do that or put a proxy with TLS in front.

In another shell with the same `ANVAY_DEMO_TOKEN`:

```bash
curl -fsS -X POST 'http://127.0.0.1:3141/v1/experience?wait=captured' \
  -H "Authorization: Bearer $ANVAY_DEMO_TOKEN" \
  -H 'Content-Type: application/json' -d '{
    "scope": "org:demo/dept:sales/agent:prospector",
    "modality": "feedback",
    "content": {"kind": "text", "text": "Rejected atlas.example: directory listing."},
    "context": {"observed_at": "2026-12-23T06:00:00Z", "labels": ["review"]},
    "idempotency_key": "demo-review-001"
  }'
```

Run it again and the same `event_id` comes back. The event can be found once
`GET /v1/events/{event_id}/status` says `indexed`, usually within a second:

```bash
curl -fsS -X POST 'http://127.0.0.1:3141/v1/recall' \
  -H "Authorization: Bearer $ANVAY_DEMO_TOKEN" \
  -H 'Content-Type: application/json' -d '{
    "scope": "org:demo/dept:sales/agent:prospector",
    "query": "directory listing",
    "include": ["events", "facts"],
    "budgets": {"per_layer_limits": {"events": 3, "facts": 2}}
  }'
```

There is a [Python client](sdk/python/README.md) without dependencies.
`--metrics-listen` serves totals for operators on a separate, private address.
The API is described in
[api/openapi.yaml](api/openapi.yaml).

## Access

Without the demo profile, nobody has access until you give it. Run this on the machine of the server, as its user, while it
runs or is stopped:

```sh
access() { ./target/release/anvaydb access --data-dir ./data "$@"; }
access new-tenant
access grant --actor agent:prospector --scope org:acme/dept:sales/agent:prospector --action capture,lookup,recall
access issue --actor agent:prospector     # Shows the token, only this once.
access list
access revoke --credential 0123456789abcdef
```

A grant is for exactly one scope, and none below it. To replace a token, issue a new one before you revoke the old one.
`access remove --actor` withdraws all that an actor has. See
[decision 0019](docs/decisions/0019-managing-access.md).

For one server with real data, with Docker, see [deploy/single-host](deploy/single-host/README.md).
To bring an application from another memory service, see [the guide](docs/moving-to-anvaydb.md).

## Facts that can be corrected

A fact has a value for a span of time. A correction replaces it without losing what
was known before:

```bash
fact() {
  curl -fsS -X POST "http://127.0.0.1:3141/v1/$1" \
    -H "Authorization: Bearer $ANVAY_DEMO_TOKEN" \
    -H 'Content-Type: application/json' -d "$2"; echo
}
claim='"scope": "org:demo/dept:sales/agent:prospector", "subject": "atlas", "predicate": "budget"'
fact facts "{$claim, \"value\": 500000, \"verified\": true,
  \"valid\": {\"from\": \"2026-01-01T00:00:00Z\"}}"
fact facts/correct "{$claim, \"value\": 800000, \"based_on\": 1,
  \"valid\": {\"from\": \"2026-02-01T00:00:00Z\"}}"
fact facts/ask "{$claim, \"valid_at\": \"2026-01-20T00:00:00Z\"}"
fact facts/ask "{$claim, \"valid_at\": \"2026-02-05T00:00:00Z\"}"
```

The answers are 500000 and 800000. Add `known_at`, with the `recorded_at` of the first
reply, to ask what was known before the correction. Facts have no part in search by
meaning. Opening a store with this version adds a place for facts, and older versions
cannot open it afterwards.

## Learning from reviews

A feedback event can have a `review`: what was judged, for which campaign, and by whom.

```bash
curl -fsS -X POST 'http://127.0.0.1:3141/v1/experience?wait=captured' \
  -H "Authorization: Bearer $ANVAY_DEMO_TOKEN" -H 'Content-Type: application/json' \
  -d '{
    "scope": "org:demo/dept:sales/agent:prospector", "modality": "feedback",
    "content": {"kind": "json", "data": {"review": {
      "subject": "company directories", "decision": "reject", "reviewer": "user:asha",
      "campaign": {"country": "US", "product": "payroll"}, "reason": "They only resell."
    }}},
    "context": {"observed_at": "2026-12-23T06:00:00Z", "labels": ["run:7"]}
  }'
```

The reply says whether it counts as a vote, or why not. All reviews of one subject and
campaign form a belief. Each reviewer has one vote in it, however many agents pass the
review on, and only their latest decision counts. A recall that names its `campaign`
returns the beliefs that apply to it, with the votes for and against and the events behind
them:

```bash
curl -fsS -X POST 'http://127.0.0.1:3141/v1/recall' \
  -H "Authorization: Bearer $ANVAY_DEMO_TOKEN" -H 'Content-Type: application/json' \
  -d '{"scope": "org:demo/dept:sales/agent:prospector", "query": "directories",
       "campaign": {"country": "US", "product": "payroll", "size": "small"},
       "include": ["beliefs", "episodes"]}'
```

Events with the same `run:` or `conversation:` label form an episode, which a recall
returns with what was said in it. No model is involved in any of this.

A person, and never an agent, can make a belief a policy of another scope with
`POST /v1/beliefs/promote`. The demo has no person. The policy is erased once all reviews
behind it are. Older versions cannot open a store after this one has. See
[decision 0011](docs/decisions/0011-learning-from-reviews.md).

### Suggested reviews

Many reviews are plain sentences. A model can suggest how to write one in the form above.
This is off by default. Name an endpoint that accepts `POST /chat/completions`, hosted or
local, and ask about one event:

```bash
export ANVAY_SUGGESTION_KEY=...   # only if the endpoint needs one
./target/release/anvaydb serve --data-dir ./demo-data --profile demo \
  --suggestion-url https://models.example/v1/chat/completions --suggestion-model example-model

curl -fsS -X POST http://127.0.0.1:3141/v1/events/EVENT_ID/suggest-reviews \
  -H "Authorization: Bearer $ANVAY_DEMO_TOKEN"
```

**The text of that event is then sent to the endpoint.** The answer names what was judged,
the decision, the campaign and the words that it rests on. Nothing is stored, and nothing
counts until somebody captures it as a review and says whose it is. The server checks that
the quote is in the text, and not whether the model understood it. How good suggestions are
has not been measured. See [decision 0012](docs/decisions/0012-suggested-reviews.md).

## Erasing events

```bash
curl -fsS -X POST http://127.0.0.1:3141/v1/events/erase \
  -H "Authorization: Bearer $ANVAY_DEMO_TOKEN" -H 'Content-Type: application/json' \
  -d '{"scope": "org:demo/dept:sales/agent:prospector", "event_ids": ["EVENT_ID"]}'
```

Once this returns, no request finds the events, nor a value of a fact for which they
were the only sources. The data is then removed from all files in the background.
`GET /v1/erasures/ERASURE_ID` says `complete` when that is done. An erasure cannot be
undone, and an erased correction does not bring back the value it replaced. Copies of
the data directory, and what an embedding provider received, are not reached. A fact
that names no source can only be withdrawn. Older versions cannot open a store after
this one has. See [decision 0010](docs/decisions/0010-erasing-events.md).

## Backups that do not bring back what was erased
A restored backup would also bring back erased events and withdrawn access. So those changes
are stored in a ledger of their own, and in a third place there is a mark of how far it goes. A restored
store opens only once it has every change up to the mark.

```sh
./target/release/anvaydb serve --data-dir ./data \
  --backup-url s3://backups/shop --ledger-url s3://ledger/shop --mark-url file:///mnt/other/mark
```

- A checkpoint is made every 23 hours, so that the newest is normally less than a day old, and the newest 7 are kept. See `--backup-interval` and
  `--backup-keep`. **Until a checkpoint is deleted, it still has what was erased since.**
- The three places must differ. Put them on different machines or accounts, or losing one can mean
  losing all. A folder must exist. For a mounted disk, use a folder on it, so that
  it is missing whenever the disk is.
- Each bucket has keys of its own: `ANVAY_BACKUP_S3_ACCESS_KEY_ID`,
  `ANVAY_BACKUP_S3_SECRET_ACCESS_KEY` and `ANVAY_BACKUP_S3_REGION`, with `_ENDPOINT` for other
  services than Amazon's, and the same with `ANVAY_LEDGER_S3_` and `ANVAY_MARK_S3_`. For keys that end soon,
  `ANVAY_BACKUP_S3_KEYS_FILE` names a file with them instead, which can be replaced while the server runs. The service has to
  support conditional writes (`If-None-Match`). Set a rule in the bucket for checkpoints that deletes
  incomplete uploads, since an interrupted backup can leave some.
- Nothing is encrypted before it is sent. Use encrypted buckets and disks.
- If the ledger or the mark cannot be reached, changes are in effect all the same, but
  an erasure stays at `recording`. Watch `anvay_ledger_pending_changes`,
  `anvay_ledger_oldest_pending_age_seconds` and `anvay_checkpoint_age_seconds`.
- To give up backups, delete all checkpoints, and start the server once without the URLs and with
  `--forget-backups`. Without that, no erasure completes any more.

After the loss of a server, make sure that it is stopped, and restore to an empty folder:

```sh
./target/release/anvaydb restore --data-dir ./restored \
  --backup-url s3://backups/shop --ledger-url s3://ledger/shop --mark-url file:///mnt/other/mark
```

- Events and facts from after the checkpoint are lost. **So are erasures and changes of access that
  were still pending.** Start the restored server where only you can reach it, such as at the
  default `--listen 127.0.0.1:3141`, repeat them, and only then let others use it. `anvaydb access list` shows
  who has access.
- If the ledger does not match the mark, no server opens the folder, and the message says why.
  Run the same command again once the reason is gone.
- An old server that still runs stops within about a minute, if it can reach the mark. What it stored meanwhile is not in
  the restored one.
- `anvaydb backup` makes a checkpoint now, and `anvaydb backup-state` shows whether the backups of a running server work.
  With `--wait-for-mark`, a server serves nobody until it is certain that no other copy of it has taken over. See
  decisions [0013](docs/decisions/0013-backups-and-restore.md) and [0023](docs/decisions/0023-backups-of-a-hosted-server.md).
- Before an upgrade, make a checkpoint. What happens then, and when a disk is full, is in
  [decision 0014](docs/decisions/0014-upgrades-and-full-disks.md).

## Moving to another server
Stop the server first. This writes all that belongs to a tenant to a new folder, as JSON Lines
with checksums, and makes a new store from it:

```sh
./target/release/anvaydb export --data-dir ./data --to ./export
./target/release/anvaydb import --from ./export --data-dir ./new-data
```

- **The files have all events in plain text, and later erasures do not reach them.** Keep them safe, and
  delete them when they are not needed.
- IDs, times and the history of facts stay the same. Grants are exported, but tokens are not. Make new
  ones with `anvaydb access issue`.
- `--tenant` chooses one if the store has several, and gives an imported one another ID. Use it for data from the demo
  profile, which sets the access of its own tenant at each start.
  `--identities names.json` gives other names to users and agents, such as `{"user:asha": "user:asha.rao"}`.
- The import only makes new stores. If it is stopped, run the same command again. **Start the server only after
  the import has succeeded.** No server opens a half-imported store. But if the export was refused, or the import
  was stopped before it marked the folder, a server would make an empty store there.
- Do not start the old server again. Nothing merges what both would store.

See [decision 0015](docs/decisions/0015-export-and-import.md) for the format.

## Search by meaning

This is off by default. To turn it on, name an endpoint that accepts
`POST /embeddings` requests with a `model` and an `input`, hosted or local:

```bash
export ANVAY_EMBEDDING_KEY=...   # only if the endpoint needs one
./target/release/anvaydb serve --data-dir ./demo-data --profile demo \
  --embedding-url https://embeddings.example/v1/embeddings \
  --embedding-model example-model --embedding-dimension 1536
```

`--embedding-version` starts over with new vectors when a model changes under the
same name. `--embedding-minimum-similarity` ignores weaker matches.
`--vector-memory-mib` is the most memory for searching scopes with many events faster, 256 by default. What is found
does not depend on it.

**The text of all events and queries is then sent to that endpoint.** The address
must use HTTPS unless it is on the same machine. Every recall says in `semantic`
whether vectors were used. If the provider fails, search by words goes on. An older
version of AnvayDB cannot open a store that was once started this way.

## License

[Apache-2.0](LICENSE)

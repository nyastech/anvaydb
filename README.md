# AnvayDB

An open-source database for AI agent memory, written in Rust. It will record
what happened, what an agent concluded, which evidence supports that, and when
the answer changed, in one process with no external database.

**Status: early development.** Today it stores events durably, suppresses
duplicate requests, enforces scoped access and processes events in background
jobs that survive crashes. It finds events by their words within one scope.
Corrections, deletion, backup and search by meaning are not built yet. The storage format may change without migration.

## Try it

With Docker:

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

The demo profile is for synthetic data only. The server does not encrypt
connections. Before opening it to a network, put a proxy with TLS in front.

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

## License

[Apache-2.0](LICENSE)

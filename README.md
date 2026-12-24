# AnvayDB

An open-source database for AI agent memory, written in Rust. It will record
what happened, what an agent concluded, which evidence supports that, and when
the answer changed, in one process with no external database.

**Status: early development.** Today it stores events durably, suppresses
duplicate requests, enforces scoped access and processes events in background
jobs that survive crashes. Search, corrections, deletion and
backup are not built yet. The storage format may change without migration.

## Try it

```bash
./bolt setup
cargo build --release
export ANVAY_DEMO_TOKEN="$(openssl rand -hex 32)"
./target/release/anvaydb serve --data-dir ./demo-data --profile demo
```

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

Run it again and the same `event_id` comes back. To see whether the event has
been processed, call `GET /v1/events/{event_id}/status` with the same token.
`--metrics-listen` serves totals for operators on a separate, private address.
The API is described in
[api/openapi.yaml](api/openapi.yaml).

## License

[Apache-2.0](LICENSE)

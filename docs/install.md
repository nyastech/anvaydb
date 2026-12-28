# Install AnvayDB 0.1.0-alpha.1

**This is an alpha.** Use it with synthetic data only. The storage format may still change without a migration.

You need Linux with Docker (macOS should work too, but was not tried), `curl` and `openssl`, about 100 MB of disk space, and port 3141 of this machine.
No account, model or key is needed. There are images for 64-bit Intel or AMD processors, and for ARM.

If your user may not use Docker, run `sudo -s` first, and stay in that shell.

## 1. Check the signature

This proves that the image was built by this repository's release workflow, from the tag of this version. It is
optional, and needs no installation:

```bash
docker run --rm ghcr.io/sigstore/cosign/cosign:v3.1.7 verify \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  --certificate-identity https://github.com/nyastech/anvaydb/.github/workflows/release.yml@refs/tags/v0.1.0-alpha.1 \
  ghcr.io/nyastech/anvaydb:0.1.0-alpha.1
```

It ends with an error if anything does not match.

## 2. Start it

The demo profile makes one tenant, with access for whoever has the token. Work in a new folder:

```bash
mkdir anvaydb-demo && cd anvaydb-demo
token="$(openssl rand -hex 32)"
(umask 077 && echo "ANVAY_DEMO_TOKEN=$token" > demo.env)
docker run -d --name anvaydb --env-file demo.env -p 127.0.0.1:3141:3141 -v anvaydb-demo:/data \
  --read-only --cap-drop=ALL --security-opt=no-new-privileges \
  ghcr.io/nyastech/anvaydb:0.1.0-alpha.1 serve --data-dir /data --profile demo
until docker exec anvaydb anvaydb health; do sleep 1; done
```

It is ready once this returns, usually within a second or two. Until then, it can print an error. If it does not return
within a minute, press Ctrl+C and look at `docker logs anvaydb`.

## 3. Store something

```bash
ask() {
  curl -fsS -X POST "http://127.0.0.1:3141/v1/$1" -H "Authorization: Bearer $token" \
    -H 'Content-Type: application/json' -d "$2"; echo
}
ask 'experience?wait=captured' '{
  "scope": "org:demo/dept:sales/agent:prospector", "modality": "feedback",
  "content": {"kind": "text", "text": "Rejected atlas.example: directory listing."},
  "context": {"observed_at": "2026-12-23T06:00:00Z", "labels": ["review"]},
  "idempotency_key": "demo-review-001"
}'
```

The reply has an `event_id`. The event is safely stored by then. Send it again, and the same `event_id` comes back.

## 4. Find it

```bash
sleep 2
ask recall '{
  "scope": "org:demo/dept:sales/agent:prospector", "query": "directory listing",
  "include": ["events"], "budgets": {"per_layer_limits": {"events": 3}}
}'
```

The reply has the event with its text. The words of a new event can be found within about a second.

## 5. Restart it

```bash
docker restart anvaydb
until docker exec anvaydb anvaydb health; do sleep 1; done
sleep 2
ask recall '{
  "scope": "org:demo/dept:sales/agent:prospector", "query": "directory listing",
  "include": ["events"], "budgets": {"per_layer_limits": {"events": 3}}
}'
```

The same event is found again.

## 6. Remove everything

```bash
docker rm -f anvaydb
docker volume rm anvaydb-demo
cd .. && rm -r anvaydb-demo
```

## Did it work?

Please [open an issue](https://github.com/nyastech/anvaydb/issues) if any step failed, or if you had to do something that
is not written here. Say which step, what it printed, and what `uname -sm` and `docker --version` print. Do not
include real data or the token.

## Next

- The [README](../README.md) shows corrections, reviews, erasing and backups. Its commands take the token from
  `ANVAY_DEMO_TOKEN`.
- Each release has a list of all that is in the image (`sbom-*.cdx.json`), a `compose.yaml` that starts exactly this
  image, and the checksums of these files.

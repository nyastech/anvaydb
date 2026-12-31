# Install AnvayDB 0.1.0-alpha.2

**This is an alpha.** Use it with synthetic data only. The storage format may still change without a migration.

You need Linux or macOS (tried on x86_64) with Docker, `curl` and `openssl`, about 100 MB of disk space, and port 3141 of this machine.
No account, model or key is needed. There are images for 64-bit Intel or AMD processors, and for ARM.

If your user may not use Docker, run `sudo -s` first. Run all commands in the same shell, since later ones use what
earlier ones set.

## 1. Get the image

```bash
docker pull ghcr.io/nyastech/anvaydb:0.1.0-alpha.2
image="$(docker image inspect -f '{{index .RepoDigests 0}}' ghcr.io/nyastech/anvaydb:0.1.0-alpha.2)"
```

`$image` now names exactly what was downloaded, by its digest.

## 2. Check the signature

This is optional, and needs no installation. It proves that the image was built by this repository's release workflow,
from the tag of this version:

```bash
docker run --rm ghcr.io/sigstore/cosign/cosign:v3.1.7 verify \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  --certificate-identity https://github.com/nyastech/anvaydb/.github/workflows/release.yml@refs/tags/v0.1.0-alpha.2 \
  "$image"
```

If anything does not match, it ends with an error. Do not go on then.

## 3. Start it

The container and its volume will both be called `anvaydb-guide`. Look whether this name is still free:

```bash
docker ps -a -q -f 'name=^/anvaydb-guide$'
docker volume ls -q -f 'name=^anvaydb-guide$'
```

That must print nothing. If it does print something, an earlier try of this guide is probably still there: remove it as
in step 7. If it can be anything else, do not go on, since that step deletes it.

The demo profile makes one tenant, with access for whoever has the token:

```bash
export ANVAY_DEMO_TOKEN="$(openssl rand -hex 32)"
docker run -d --name anvaydb-guide -e ANVAY_DEMO_TOKEN -p 127.0.0.1:3141:3141 -v anvaydb-guide:/data \
  --read-only --cap-drop=ALL --security-opt=no-new-privileges \
  "$image" serve --data-dir /data --profile demo
until docker exec anvaydb-guide anvaydb health; do sleep 1; done
```

It is ready once this returns, usually within a second or two. Until then, it can print an error. If it does not return
within a minute, press Ctrl+C and look at `docker logs anvaydb-guide`.

## 4. Store something

```bash
call_api() {
  curl -fsS -X POST "http://127.0.0.1:3141/v1/$1" -H "Authorization: Bearer $ANVAY_DEMO_TOKEN" \
    -H 'Content-Type: application/json' -d "$2"; echo
}
call_api 'experience?wait=captured' '{
  "scope": "org:demo/dept:sales/agent:prospector", "modality": "feedback",
  "content": {"kind": "text", "text": "Rejected atlas.example: directory listing."},
  "context": {"observed_at": "2026-12-23T06:00:00Z", "labels": ["review"]},
  "idempotency_key": "demo-review-001"
}'
```

The reply has an `event_id`. The event is safely stored by then. Send it again, and the same `event_id` comes back.

## 5. Find it

```bash
sleep 2
call_api recall '{
  "scope": "org:demo/dept:sales/agent:prospector", "query": "directory listing",
  "include": ["events"], "budgets": {"per_layer_limits": {"events": 3}}
}'
```

The reply has the event with its text. The words of a new event can be found within about a second.

## 6. Restart it

```bash
docker restart anvaydb-guide
until docker exec anvaydb-guide anvaydb health; do sleep 1; done
sleep 2
call_api recall '{
  "scope": "org:demo/dept:sales/agent:prospector", "query": "directory listing",
  "include": ["events"], "budgets": {"per_layer_limits": {"events": 3}}
}'
```

The same event is found again.

## 7. Remove everything

```bash
docker rm -f anvaydb-guide
docker volume rm anvaydb-guide
```

## Did it work?

Please [open an issue](https://github.com/nyastech/anvaydb/issues) if any step failed, or if you had to do something that
is not written here. Say which step, what it printed, and what `uname -sm` and `docker --version` print. Do not
include real data or the token.

## Next

- The [README](../README.md) shows corrections, reviews, erasing and backups. Its commands take the token from
  `ANVAY_DEMO_TOKEN`, which step 3 set.
- Releases after 0.1.0-alpha.2 also have the server as a program for Linux, `anvaydb-linux-amd64` and `anvaydb-linux-arm64`, for
  use without Docker. It needs glibc 2.38 and libstdc++, such as on Ubuntu 24.04 or Debian 13. Check it with the checksums, and
  make it executable with `chmod +x`. The guide above was tested with the image only.
- Each release has a list of all that is in the image (`sbom-*.cdx.json`), a `compose.yaml` that starts exactly this
  image, and the checksums of these files.

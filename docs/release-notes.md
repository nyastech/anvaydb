**This is an alpha.** Use it with synthetic data only. The storage format may still change without a migration.

[Install it](https://github.com/nyastech/anvaydb/blob/v0.1.0-alpha.2/docs/install.md) with Docker, on Intel, AMD or ARM.

## What is new since alpha.1
**If you use alpha.1, upgrade.** If its server was killed while it applied deletions, most easily just after a start,
search could stand still after the next start. New events were stored but not found, and erasures did not finish. No test
lost an event by this. It is fixed, and upgrading is enough: the next start repairs it.

- **Access without the demo profile:** `anvaydb access` makes tenants, and gives and withdraws grants and tokens,
  while the server runs or is stopped.
- **An example for one server with a disk of its own,** in `deploy/single-host`, with backups, upgrades, and the way back.
  A hosted installation of it was not tested.
- **Tools to move from another memory service,** in the Python client, with a way back. The guide is
  `docs/moving-to-anvaydb.md`. They need SQLite, and an adapter for the other service that you write.

The storage format is the same, so going back to alpha.1 works too. It then has the fault of search again, and cannot
withdraw access. Make a backup first in any case.

## What it does
- Stores events durably, once each, and finds them by their words, and with an embedding provider by their meaning.
- Keeps what was known before a correction, and learns from structured reviews.
- Lets each agent see only the scopes it may see.
- Erases events with all that rests on them. Backups do not bring them back.
- Exports a tenant to plain files, and imports it elsewhere.

## What to know
- One server uses one volume. There is no replication.
- Connections are not encrypted. Put a proxy with TLS in front.
- It was measured with synthetic data only. The records are in `verification/`.

## Check the files
`image.txt` names the image by its digest. To check the other files, put them in one folder. If the signature does not match, do not use them:

```bash
cosign verify-blob SHA256SUMS --bundle SHA256SUMS.sigstore.json \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  --certificate-identity https://github.com/nyastech/anvaydb/.github/workflows/release.yml@refs/tags/v0.1.0-alpha.2 \
  && sha256sum -c SHA256SUMS
```

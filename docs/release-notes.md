**This is an alpha.** Use it with synthetic data only. The storage format may still change without a migration.

[Install it](https://github.com/nyastech/anvaydb/blob/v0.1.0-alpha.1/docs/install.md) with Docker, on Intel, AMD or ARM.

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
  --certificate-identity https://github.com/nyastech/anvaydb/.github/workflows/release.yml@refs/tags/v0.1.0-alpha.1 \
  && sha256sum -c SHA256SUMS
```

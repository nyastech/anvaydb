**This is an alpha.** Use it with synthetic data only. The storage format may still change without a migration.

[Install it](https://github.com/nyastech/anvaydb/blob/v0.1.0-alpha.3/docs/install.md) with Docker, on Intel, AMD or ARM.

## What is new since alpha.2
- **The server can encrypt connections itself,** with `--tls-cert` and `--tls-key`, so it needs no proxy for that. The
  [guide for one server](https://github.com/nyastech/anvaydb/tree/v0.1.0-alpha.3/deploy/single-host#encrypt-requests) says how.
  The Python client can trust a certificate of your own with `ca_file`.
- **`anvaydb access bootstrap` sets up a new store in one step:** a tenant, what one actor may do, and its token.
  **`anvaydb access replace`** adds a new token for the same actor. You make the tokens yourself and give them in a file. Both
  commands can be repeated if an answer was lost. That never brings back what was withdrawn.
- **The server is also here as a program for Linux,** for use without Docker. It is the one from the tested image. It was started
  on Ubuntu 24.04, and needs glibc 2.38 and libstdc++.

Nothing changes for you if you use none of this. The storage format is the same, so going back to alpha.2 works too. Make a
backup first in any case. **But alpha.2 ignores a certificate and answers without encryption,** so close its address to the
network before. **If you still use alpha.1, upgrade:** its search could stand still after a kill.

## What it does
- Stores events durably, once each, and finds them by their words, and with an embedding provider by their meaning.
- Keeps what was known before a correction, and learns from structured reviews.
- Lets each agent see only the scopes it may see.
- Erases events with all that rests on them. Backups do not bring them back.
- Exports a tenant to plain files, and imports it elsewhere.

## What to know
- One server uses one volume. There is no replication.
- Connections are not encrypted unless you give the server a certificate or put a proxy with TLS in front.
- A new certificate counts only after a restart. No certificate of a public authority was tried.
- It was measured with synthetic data only. The records are in `verification/`.

## Check the files
`image.txt` names the image by its digest. To check the other files, put those that you need in one folder, with
`SHA256SUMS` and `SHA256SUMS.sigstore.json`. If the signature does not match, do not use them:

```bash
cosign verify-blob SHA256SUMS --bundle SHA256SUMS.sigstore.json \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  --certificate-identity https://github.com/nyastech/anvaydb/.github/workflows/release.yml@refs/tags/v0.1.0-alpha.3 \
  && sha256sum --ignore-missing -c SHA256SUMS
```

**Each file that you check has to be in the output with `OK`.** `SHA256SUMS` and its signature are not in it. A file with another name is
left out without an error.

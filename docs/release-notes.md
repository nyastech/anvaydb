**This is an alpha.** Use it with synthetic data only. The storage format may still change without a migration.

[Install it](https://github.com/nyastech/anvaydb/blob/v0.1.0-alpha.4/docs/install.md) with Docker, on Intel, AMD or ARM.

## What is new since alpha.3
Most of this is for a service that runs AnvayDB for others. [Decision 0023](https://github.com/nyastech/anvaydb/blob/v0.1.0-alpha.4/docs/decisions/0023-backups-of-a-hosted-server.md)
has the details. **Backups to real S3 were not tried,** only to an imitation that checks no signature.

- **`anvaydb backup` makes a checkpoint while the server runs.** Before, the server had to be stopped for that.
- **`anvaydb backup-state` shows how the backups are doing:** the age of the newest checkpoint, what is not stored outside yet,
  and the last failures.
- **Keys for a bucket can come from a file,** such as `ANVAY_BACKUP_S3_KEYS_FILE`. New keys in it count without a restart.
- **With `--wait-for-mark`, or `ANVAY_WAIT_FOR_MARK=true`, a server serves nobody until it is certain** that no other copy of its store has taken over.

Two things change even if you use none of this:
- While a server opens its store, clients cannot connect. Before, they could, and waited.
- **If something watches your log, add `older checkpoints could not be deleted`.** If only that fails, the new checkpoint counts now and
  `anvaydb backup` succeeds. Before, the command failed and the log had `a checkpoint could not be made`. Checkpoints that stay still have
  what was erased since.

The storage format is the same, so going back to alpha.3 works too. Make a backup first in any case. **But alpha.3 knows neither the
files with keys nor the waiting:** it does not start if a bucket has its keys only in a file, or with
`--wait-for-mark`, and it ignores `ANVAY_WAIT_FOR_MARK`. The guide for one
server says what to do with the keys. **If you still use alpha.1, upgrade:** its search could stand still after a kill.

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
  --certificate-identity https://github.com/nyastech/anvaydb/.github/workflows/release.yml@refs/tags/v0.1.0-alpha.4 \
  && sha256sum --ignore-missing -c SHA256SUMS
```

**Each file that you check has to be in the output with `OK`.** `SHA256SUMS` and its signature are not in it. A file with another name is
left out without an error.

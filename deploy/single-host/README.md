# One server on a machine of its own

This runs AnvayDB as real data would need it: one server, one disk, backups elsewhere, and nobody has access until you give it.
**AnvayDB is still an alpha. Use it with synthetic data only until a release says otherwise.**
[Decision 0020](../../docs/decisions/0020-one-server-on-its-own-machine.md) says why it is built so.

**There is one server.** While its machine is down or it is upgraded, nobody can use it. If the disk is lost, so is what was
stored after the last checkpoint, which is up to a day by default.

## What you need
- A Linux machine with Docker Compose 2.24 or later, which nothing else depends on.
- A disk of its own for the data, that outlives the machine. Encrypt it.
- Three places for backups that do not fail together. See [the README](../../README.md#backups-that-do-not-bring-back-what-was-erased).
- A certificate, a proxy with TLS, or a private network. [Requests are not encrypted](#encrypt-requests) otherwise.

## Set it up
Mount the disk, such as at `/mnt/anvaydb`, and make a folder **on** it. The server runs as user 65532:

```bash
sudo install -d -o 65532 -g 65532 -m 700 /mnt/anvaydb/data
```

If the disk is not mounted later, this folder is missing and nothing starts. With `/mnt/anvaydb` itself, a new and empty
store would be made instead.

Copy `settings.env.example` to `settings.env`, make it readable only by you, and fill it in. Then write `.env` beside it:

```bash
ANVAY_IMAGE=ghcr.io/nyastech/anvaydb@sha256:...   # From the release. Check its signature first.
ANVAY_DATA=/mnt/anvaydb/data
ANVAY_ADDRESS=127.0.0.1:3141                      # Or the private address for the proxy.
ANVAY_MEMORY=4g
```

```bash
docker compose up -d --wait
```

**A server whose backups fail is still healthy, so look.** Make a checkpoint now as below. It has to say
`made checkpoint` and an ID. Once you have given access, `access list` has to show `"pending":0`. Later, let something tell
you when `docker compose logs` has `a checkpoint could not be made`, `older checkpoints could not be deleted` or
`changes could not be stored outside this server`.
From 0.1.0-alpha.4 on, `docker compose exec anvaydb anvaydb backup-state --data-dir /data/store` shows how the backups are doing.

Docker does not try again if the disk is mounted later than it starts. Let it wait for the disk with
`sudo systemctl edit docker`, and then restart the machine once to see that all comes back:

```ini
[Unit]
RequiresMountsFor=/mnt/anvaydb
```

## Give access
```bash
access() { docker compose exec -T anvaydb anvaydb access --data-dir /data/store "$@"; }
access new-tenant
access grant --actor agent:prospector --scope org:acme/dept:sales/agent:prospector --action capture,lookup,recall
access issue --actor agent:prospector   # Shows the token, only this once.
```

`access` needs release 0.1.0-alpha.2 or later. Whoever can use Docker on this machine can give access and read everything.

**To replace a token,** issue a new one, give it to the application, and then withdraw the old one with
`access revoke --credential` and the name that `access list` shows. Nothing has to be restarted.

**To set up access in one step,** or to give a token that you made yourself, use `bootstrap` and `replace` with `--token-file`.
Both can be repeated if an answer was lost. They need release 0.1.0-alpha.3 or later. In a new store, instead of the three
commands above, first make a token. This does not replace a file that is there already:

```bash
(umask 077; set -C; random="$(openssl rand -hex 32)" && echo "anvay_$random" > token)
```

Keep the file until the application has it. Then run this, and repeat **only this** if you get no answer:

```bash
access bootstrap --actor agent:prospector --scope org:acme/dept:sales/agent:prospector \
  --action capture,lookup,recall --token-file /dev/stdin < token
```

The command runs in the container, which does not see the files of this machine. So the token goes in through `/dev/stdin`.

## Encrypt requests
The server can do it by itself, from release 0.1.0-alpha.3 on. Put these on the disk, beside the store: the
certificate, followed by those between it and the authority, its key, and the certificate of the authority:

```bash
sudo install -d -o 65532 -g 65532 -m 700 /mnt/anvaydb/data/tls
sudo install -o 65532 -g 65532 -m 600 certificate.pem key.pem ca.pem /mnt/anvaydb/data/tls/
```

Add this to `settings.env`. The last two are for the check that Docker makes:

```bash
ANVAY_TLS_CERT=/data/tls/certificate.pem
ANVAY_TLS_KEY=/data/tls/key.pem
ANVAY_HEALTH_CA_FILE=/data/tls/ca.pem       # The authority that signed it. See below without one.
ANVAY_HEALTH_SERVER_NAME=memory.example     # A name in the certificate.
```

Then run `docker compose up -d --wait`. Requests without encryption are refused from then on. A new certificate counts after
`docker compose restart`. Watch when it ends, since the server does not.

Without an authority, make a certificate that signs itself. Give `certificate.pem` to each client, and also use it as
`ca.pem`. `CA:FALSE` is needed: many clients refuse a server whose certificate says that it is an authority.

```bash
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 365 -subj /CN=anvaydb \
  -addext basicConstraints=critical,CA:FALSE -addext subjectAltName=DNS:memory.example \
  -keyout key.pem -out certificate.pem
```

## Change something
Each of these stops the server, except where it says otherwise. **Applications have to send a request again if they get no answer,** with the same
`idempotency_key`, so that nothing is lost or stored twice.

| To | Do this |
|---|---|
| Restart | `docker compose restart` |
| Make a checkpoint now | While the server runs: `docker compose exec anvaydb anvaydb backup --data-dir /data/store`. It goes on meanwhile. **While it is stopped, as in the steps below:** `docker compose run --rm anvaydb backup --data-dir /data/store`. Before 0.1.0-alpha.4, a running server has to be stopped for it: `docker compose stop`, the second command, `docker compose up -d --wait` |
| Give it more memory | Set `ANVAY_MEMORY`, then `docker compose up -d --wait` |
| Move to a larger disk | Stop, make a checkpoint, make the folder on it as in the setup, copy with `sudo cp -a /mnt/anvaydb/data/. /mnt/larger/data/`, set `ANVAY_DATA`, start. Delete the old folder only once all works |
| Upgrade | Stop, make a checkpoint **and write down its ID**, set `ANVAY_IMAGE`, start |
| Go back | Stop, make a checkpoint, set the old `ANVAY_IMAGE`, start. If the old server refuses the store, see below |

**Releases before 0.1.0-alpha.3 cannot encrypt.** They ignore the certificate and answer without encryption at the same address,
and Docker calls them healthy. If you use a certificate, first put a proxy with TLS in front, or set `ANVAY_ADDRESS` to one
that no network reaches.

**Releases before 0.1.0-alpha.4 know no files with keys,** such as `ANVAY_BACKUP_S3_KEYS_FILE`, and do not start if a bucket has its keys
only there. To go back, first make the checkpoint. Then put **keys that do not end** into `settings.env`, in place of the
file, since newer releases refuse both together. With keys that end, which also need `ANVAY_BACKUP_S3_SESSION_TOKEN` and the same for the
other places, backups stop after a while, although the server still looks healthy. The old releases also ignore `ANVAY_WAIT_FOR_MARK`.

**If the old server refuses the store,** its format is newer. Then only the checkpoint from before the upgrade helps, and what
was stored since is not in it. Set `ANVAY_DATA` to a new folder, and restore with the ID that you wrote down, since the newest
one is taken otherwise:

```bash
docker compose run --rm anvaydb restore --data-dir /data/store --checkpoint <ID>
```

Do this in place of the restore below, with all the rest that is said there.

**Only the newest 7 checkpoints are kept, and those that you make yourself count too.** So the one from before the upgrade can
be gone within a day. Before you upgrade, set `ANVAY_BACKUP_KEEP` in `settings.env` high enough for as long as you may want to
go back, such as to 30. Older checkpoints also keep what was erased since, so lower it again later. A change of `settings.env` counts
only after `docker compose up -d --wait`, and the next checkpoint then deletes the older ones.

Never start two servers on copies of one disk. On the same disk, the second one refuses to start. That does not hold for network
file systems without locks, so do not use those.

## If the disk is lost
Make sure that the old server is stopped. Make an empty folder on a new disk as above. In `.env`, set `ANVAY_DATA` to it and
`ANVAY_ADDRESS` to one that no proxy or application uses, such as `127.0.0.1:3999`:

```bash
docker compose run --rm anvaydb restore --data-dir /data/store &&
  docker compose up -d --wait
```

**Do not start the server if the restore failed.** It could make a new and empty store in that folder. Look at the message.
If a place could not be reached, run the same command again.

**If it names changes that it cannot be sure about, do not just accept them.** If marks are missing or old, put the newest ones
back first, and run the same command again. Otherwise read the changes. They are in the place of
the ledger, in files with one change per line. `--accept-unmarked` with the code from the message does two things:
- It **takes over** the changes after the last mark, which nothing confirms. The message says only how many: they are the last ones
  in the files that it does not name. Somebody who can write to the ledger could have added access there. Accept them only if they
  are right. If not, move those files to another place, run the command again, and repeat the right changes by hand.
- It **leaves out** the changes in the files that the message names. An erasure or a withdrawal among them would be undone. Accept
  that only if you can do without them, and then repeat each erasure and withdrawal that you find there.

If the message says after such a move that the ledger has no intact entries, a moved file also had changes from before the mark.
Put it back unchanged, and run the command again to see the code. What is wrong in the file can then only be accepted together with
the rest, and an erasure is final. Run only the first of the two commands above, with `--accept-unmarked` and that code, so that
the server does not start yet.
Withdraw wrong access, and only then start it:

```bash
docker compose run --rm anvaydb access --data-dir /data/store list
docker compose run --rm anvaydb access --data-dir /data/store revoke --credential NAME
docker compose run --rm anvaydb access --data-dir /data/store \
  withdraw --actor agent:prospector --scope org:acme/dept:sales/agent:prospector --action capture
```

**Erasures and changes of access that were not stored outside yet are undone.** Look at `access list`, and repeat what is
missing. A token that you withdrew just before the loss could work again. Only then set the old address and start again.

Do all this once before you need it.

## Leave
Stop the server, and make a folder for the export that user 65532 can write to:

```bash
docker compose run --rm -v /mnt/export:/export anvaydb export --data-dir /data/store --to /export/shop
```

It has everything in plain text except tokens. Set up the other machine as above, but do not start it yet. **It needs three
places of its own for backups.** With those of the old store, a later restore would find two stores. Copy the export so that
user 65532 can read it, and then:

```bash
docker compose run --rm -v /mnt/export:/export anvaydb import --from /export/shop --data-dir /data/store &&
  docker compose up -d --wait
```

Issue new tokens there. Do not start the old server again, since nothing merges what both would store. Delete the export
once you do not need it: later erasures do not reach it.

## On Nyas
**Nobody has tried this on hosted Nyas yet.** The tests run in local Docker. What an installation there needs:

- An instance of its own with this example on it, and one persistent block volume, mounted as above. An ordinary app
  deployment does not fit, unless its disk is kept when the app is deployed again.
- One instance at a time. Stop the old one before another gets the volume. Do not scale it, and do not deploy with an overlap.
- The image by its digest, and a private address. Only the application and the proxy may reach it.
- A token for each application with only the scopes that it needs. Keep it in the secrets of the application.
- Backups outside the account or region of the volume.
- A stop that waits at least 20 seconds, and `GET /v1/admin/ready` to tell if it is ready.

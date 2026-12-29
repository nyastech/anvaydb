# One server on a machine of its own

This runs AnvayDB for real data: one server, one disk, backups elsewhere, and nobody has access until you give it.
[Decision 0020](../../docs/decisions/0020-one-server-on-its-own-machine.md) says why it is built so.

**There is one server.** While its machine is down or it is upgraded, nobody can use it. If the disk is lost, so is what was
stored after the last checkpoint, which is up to a day by default.

## What you need
- A Linux machine with Docker Compose 2.24 or later, which nothing else depends on.
- A disk of its own for the data, that outlives the machine. Encrypt it.
- Three places for backups that do not fail together. See [the README](../../README.md#backups-that-do-not-bring-back-what-was-erased).
- A proxy with TLS, or a private network. Requests are not encrypted.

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

## Give access
```bash
access() { docker compose exec -T anvaydb anvaydb access --data-dir /data/store "$@"; }
access new-tenant
access grant --actor agent:prospector --scope org:acme/dept:sales/agent:prospector --action capture,lookup,recall
access issue --actor agent:prospector   # Shows the token, only this once.
```

`access` came after release 0.1.0-alpha.1, so it needs a later one. Whoever can use Docker on this machine can give
access and read everything.

**To replace a token,** issue a new one, give it to the application, and then withdraw the old one with
`access revoke --credential` and the name that `access list` shows. Nothing has to be restarted.

## Change something
Each of these stops the server. **Applications have to send a request again if they get no answer,** with the same
`idempotency_key`, so that nothing is lost or stored twice.

| To | Do this |
|---|---|
| Restart | `docker compose restart` |
| Make a checkpoint now | `docker compose stop`, `docker compose run --rm anvaydb backup --data-dir /data/store`, `docker compose up -d --wait` |
| Give it more memory | Set `ANVAY_MEMORY`, then `docker compose up -d --wait` |
| Move to a larger disk | Stop, make a checkpoint, copy with `sudo cp -a /mnt/anvaydb/data/. /mnt/larger/data/`, set `ANVAY_DATA`, start. Delete the old folder only once all works |
| Upgrade | Stop, make a checkpoint, set `ANVAY_IMAGE`, start |
| Go back | The same with the old image. **If the old server refuses the store, its format is newer.** Then restore the checkpoint from before the upgrade to a new folder. What was stored since is not in it |

Never start two servers on copies of one disk. On the same disk, the second one refuses to start. That does not hold for network
file systems without locks, so do not use those.

## If the disk is lost
Make sure that the old server is stopped. Make an empty folder on a new disk as above, set `ANVAY_DATA`, and:

```bash
docker compose run --rm anvaydb restore --data-dir /data/store
docker compose up -d --wait
```

Do it once before you need it.

## Leave
Stop the server, and make a folder for the export that user 65532 can write to:

```bash
docker compose run --rm -v /mnt/export:/export anvaydb export --data-dir /data/store --to /export/shop
```

It has everything in plain text except tokens. On the other machine, `import --from /export/shop --data-dir /data/store`
makes a new store from it. Then issue new tokens there.

## On Nyas
**Nobody has tried this on hosted Nyas yet.** The tests run in local Docker. What an installation there needs:

- An instance of its own with this example on it, and one persistent block volume, mounted as above. An ordinary app
  deployment does not fit, unless its disk is kept when the app is deployed again.
- One instance at a time. Stop the old one before another gets the volume. Do not scale it, and do not deploy with an overlap.
- The image by its digest, and a private address. Only the application and the proxy may reach it.
- A token for each application with only the scopes that it needs. Keep it in the secrets of the application.
- Backups outside the account or region of the volume.
- A stop that waits at least 20 seconds, and `GET /v1/admin/ready` to tell if it is ready.

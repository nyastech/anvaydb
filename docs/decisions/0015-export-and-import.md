# 0015: Export and import

Status: accepted. Tested by V12a.

A tenant can leave with all that belongs to it, as files that need no AnvayDB to be read, and go on in
another server. A backup is not that: it has the whole store in the form of one version, and it stays
bound to its ledger.

## What an export is
A folder with these files. Each `.jsonl` file has one JSON object in each line. Every time is in
microseconds since 1970, in UTC.

| File | One line for each |
|---|---|
| `grants.jsonl` | grant of access, also those that are withdrawn or have expired |
| `changes.jsonl` | entry of the change log, by its number, without gaps |
| `erasures.jsonl` | erasure, with who asked for it and when, but nothing of what was erased |
| `erased.jsonl` | erased event, by its ID, so that nothing stores it again |
| `events.jsonl` | event: ID, number, actor, times, and its request as the store keeps it; `vote` says for whom a review counts |
| `event_keys.jsonl` | idempotency key of an event, with the SHA-256 of its request unless it is erased |
| `claims.jsonl` | fact, with what is true of all its versions |
| `versions.jsonl` | version of a fact: its value, when it held, when it was known, and its sources |
| `fact_keys.jsonl` | idempotency key of a change of a fact |
| `forgotten.jsonl` | fact of which an erasure left nothing, with its last revision |
| `beliefs.jsonl` | belief: its ID, subject and campaign. The reviews in the events say the rest |
| `policies.jsonl` | approved policy, with the reviews it rests on |

The request of an event is not always what a client sent: the API puts the labels and the time from `context` into
fields of their own, and a promotion makes the request of its approval.

`manifest.json` has the version of the format, the server and store it came from, the tenant, all
identities that the records name, the names of the embedding models, and for each file its records,
bytes and SHA-256. It is written last, so an export without it never ended. `manifest.sha256` is the
checksum of the manifest, for `sha256sum -c`.

A change that an earlier build would misread raises the version. A build refuses versions that it does
not know, and names both.

## What it does not have
- **Credentials**, not even as hashes. After an import nobody has access until someone gets a new one.
- What erasures have removed. What one has only hidden so far is first removed for good. The idempotency key of an
  erased event stays, without the hash of its request, so that nothing is stored again. Put nothing personal in keys.
- The text index and vectors, which are built again. With an embedding provider, that sends it all texts again.
- The number of the last change of a scope if all that it changed is gone. It tells whether an index can still have
  something that is deleted, and a new index never had it.
- Background jobs. The import starts those that each event needs.
- The ledger of backups. An imported store has a new ID, and needs places of its own.

## Import
- Only to a new store. Nothing is merged into one that has data, because IDs, change numbers and
  idempotency keys of both could conflict.
- All or nothing. The checksums of all files are checked before the folder is made. It is marked before
  anything is stored and until the end, as during a restore, so no server opens a store that is not whole. The same
  command starts it anew. If the export itself is refused, or the import is stopped before the mark, a server
  that is started there makes an empty store.
- The records have to fit each other: a source has to exist, a number may not be missing. At the end the
  new store is exported again, in memory, and has to give the same records. The checks of an export
  apply to it too.
- IDs, times, revisions and change numbers stay as they were, so that answers about the past and
  references from other systems stay right.
- `--identities` gives other names to users, agents and others. Two may not become one, since two reviewers
  would then count as one, and nobody may become another kind. Texts are evidence, and stay as they are, also
  where they have an earlier name. The store keeps the new name of a reviewer beside the vote.

## Why with a stopped server
An export has to be of one moment, and has to end the erasures first. With the server stopped, both are
simple, and nothing is stored in the old place that the new one never gets. The cost is that the server is
away meanwhile. To keep a copy without that, use backups.

## Limits
- **An export is a copy that the store does not know.** Later erasures do not reach it. It is not encrypted. Keep
  it safe, and delete it when it is not needed.
- It is always a whole tenant. One scope alone would lack the grants and sources from others.
- The checksums find damage, not forgery. Whoever can change the files can also change the checksums. Import
  only what you trust. Files that fit to each other are taken as they are, also with times far in the future.
- An export refuses a store with a damaged record. One that is missing is noticed only if another names it. Nothing
  names a grant, one of several versions of a fact, the key of an erased event, or the key of a change
  without sources.
- An erasure whose data is gone from the store, but not yet from all of its files, has the time of its request as
  `completed_at`. The export itself has nothing of it.
- After a move, two servers can have the same tenant. Nothing stops the old one, so stop it for good.
- Builds from before this decision do not know the new name of a reviewer that `--identities` gave. If one opens such
  a store and an erasure has to repair a damaged vote, the vote counts for the earlier name. Do not open an
  imported store with an earlier build. The version of the store stays, since all else is the same.
- The import of an export by a later version is tested once there is a later version.

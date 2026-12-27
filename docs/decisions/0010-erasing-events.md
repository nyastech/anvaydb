# 0010: Erasing events

Status: accepted for phase 6.

## Three steps
1. **Hidden.** One synced batch removes the locations of the events, adds them to
   the ledger and tells the index. The request is then acknowledged. Every read
   starts from a location, so nothing sent afterwards finds the events. Only their
   IDs are read and written, so 10,000 fit into one request.
2. **Purged.** In the background, their contents, jobs, vectors, retry
   fingerprints and all that rests on them are deleted or rewritten.
3. **Complete.** Deleted data stays in the files of RocksDB and of the text index
   until these are rewritten. The files that can hold it are rewritten at once, and
   the old logs are removed. Only then is the erasure reported as complete.

If a later step fails, for example because a record is damaged, the erasure stays
incomplete and is tried again. What it hides stays hidden.

## What rests on an event
- A version of a fact that names sources is kept while one of them is left. It then
  no longer names the erased ones. If none is left, it is erased, including its past
  versions. A fact that never named a source is not affected.
- **An erased correction does not bring back the value it replaced.** Someone found
  that value to be wrong, and an erasure is no reason to believe it again. The claim
  has no value for that time until one is recorded. Questions about what was known
  before the correction are still answered.
- If the sources of a correction are erased, its reason is removed from what it
  closed.
- A claim without any version left loses its names. The number of its last revision
  stays under its ID, so that an old correction cannot match a later claim.
- Until a scope is purged, every read checks the sources of its facts against the
  ledger. Afterwards there is nothing left to check, so it costs nothing.
- Facts are found through a list of what rests on each event. Stores made before get
  it when they are opened.

## Retries
A key whose event or fact was erased stays known, or a late retry would bring the
content back. It gets a 409, `ERASED`. Only the hash of the content is removed. Keys
are kept, so they should not contain personal data.

## The ledger
It has an entry for each erased event and each erasure: IDs, scope, actor, times and
numbers of changes, and never any content. Each erasure takes a number of the control
sequence, as changes of access do. Phase 7 uses both to apply erasures again after a
restore. The ledger is in its own column family, `erasures`. Opening a store with
this version adds it, and older servers can no longer open the store. They would
ignore the ledger.

## Access
`Erase` is a new action for exactly one scope. IDs that are unknown or belong to
another scope are listed as not found, alike. Repeating a request changes nothing and
names the erasures that already cover its events.

## Rewriting files
- Only the key ranges that the erasure touched are compacted, and only the segments of
  the text index with deleted entries. That still can take minutes in a large store, so
  erasures that wait are handled together, and after each round the server rests for
  nine times as long as it took. Ranges with keys in the same file are compacted as one.
- A purge has many small writes in a row. Each lets waiting requests go first, and after
  each step the purge rests as long as the step took.
- RocksDB's manifest has the first and last key of each file, also of deleted ones, and
  the name of a fact is part of its key. So every flush or compaction starts a new
  manifest, and an erasure is complete only when those from before are gone.
- RocksDB deletes a replaced file only when no read uses it and no older compaction is
  still running. An erasure is complete only when those files are gone too. Others are
  purged meanwhile.
- The files of an earlier text index have to be gone as well. If one cannot be removed, or
  nobody can tell whose it is, no erasure completes. The log names the folder. The data is
  still removed from all other files.
- Removed files are synced away before an erasure completes, or a power loss could bring
  them back.
- An erasure that cannot be purged is tried again later and later, without holding up the
  others. Rewriting files is shared: while a file cannot be rewritten or deleted, no
  erasure completes, though all are still hidden and purged.
- Compaction can move RocksDB to a new log between two writes. While files are
  rewritten, and only then, the check of the live log accepts that it is gone if there
  is a newer one. A log lost at that very time is noticed at the next start, since
  RocksDB keeps a list of the logs it needs.

## Stores of an earlier version
At the first start, the facts and keys that rest on each event are listed once. Such a
store can have a damaged fact whose sources cannot be read. No erasure in its scope then
completes, though its events are hidden at once. The log and the metrics show it. If the
list of facts itself cannot be read to its end, nobody knows whose facts are missing, so
this then holds for all scopes until the store is repaired. A store of an earlier version
may also not say which sets of vectors were dropped, so the first erasure rewrites all
files with vectors.

## Limits
- Whether a claim can have many values is decided by its first verified one. If an
  erased value was verified and no verified one is known now, the next one decides it,
  even if its history still has others. For a value that had already been withdrawn, this
  holds only once it is purged.
- The reason given for a version stays while the version does, even if some of its
  sources are erased.
- The hash of an erased content can stay in old blocks of files with keys until RocksDB
  compacts them in its normal course.
- What was sent to an embedding provider before the erasure is not recalled from there. A
  text that was read just before can still be sent just after it. If the provider refuses
  a text, the server checks that the event is still there before it sends a shorter part. An
  erasure in the moment between that check and the sending is not noticed.
- A reply that was being sent while the erasure was acknowledged still arrives.
- File systems and disks can keep old blocks. Use an encrypted disk if that matters.
- Copies made of the data directory are not reached. Phase 7 covers backups.
- A fact that names no source cannot be erased yet, only withdrawn, and its history
  stays.

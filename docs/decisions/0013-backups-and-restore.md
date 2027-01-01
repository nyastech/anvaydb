# 0013: Backups, and what a restore must not bring back

Status: accepted for phase 7.

A backup is a copy of the past. Restored as it is, it brings back events that were erased
and access that was withdrawn since. So these changes are kept apart from the backups, and a
restored store serves nothing until it has all of them.

## Three places
| Place | What is in it | Setting |
|---|---|---|
| Checkpoints | Copies of the whole database | `--backup-url` |
| Ledger | Every change of access and every erasure, in order | `--ledger-url` |
| Mark | How far the ledger goes, and its hash | `--mark-url` |

- Each is a folder (`file:///...`, such as one mounted from another machine) or an S3 bucket
  (`s3://bucket/prefix`). Each S3 place has credentials of its own, from the environment
  or from a file (0023).
- They must differ, and none may be inside another or inside the data directory. The server cannot
  tell whether two of them are on one disk or in one account. **Only the operator can keep them apart,**
  and that is what the protection rests on.
- Two buckets with one name count as one, whatever their services are, since one service can have several
  addresses. Two prefixes in one bucket are accepted if none is inside the other, as two folders on one
  disk are. They are lost together, so that is for the operator to weigh.
- What is stored in a folder can be read only by the user of the server.
- All three are off by default. A ledger needs a mark, and a backup needs both.

## The ledger
- Each change of access and each erasure has had a number since phase 1. Now it also has an
  entry with that number in the store, written in the same batch: `control`, a new column
  family. An older server cannot open the store then.
- An entry has the hash of the one before, so none can be left out, added or changed without
  changing the hash of the last one.
- An entry of access holds the record as it is stored. For a credential, that is the hash of the
  token, which must be random. An entry of an erasure holds IDs, scope, actor and time, and
  never contents.
- A store of an earlier version starts its ledger at its present number. There is no
  checkpoint from before, since that version could not make one.
- All entries of one write are stored outside as one object, however large. A restore never ends in the
  middle of a write, with a new token but not its grants, for example.

## Publishing
- Order: local commit, ledger, mark, then *stored*. A change takes effect with the
  local commit and never waits for the other places.
- Objects of the ledger and marks are only ever created, never replaced: the store
  refuses to create one that exists. Marks are numbered. The newest one counts, and the next one
  can be made only by who knows the present one. So a late retry cannot replace a newer mark.
- An answer can be lost. If there is a mark already that this copy of the store made, and its ledger
  leads to it, the server goes on from that.
- After a crash between the ledger and the mark, the next start finds the object, checks that it
  says the same, and goes on with the mark.
- If the marks of a store are missing although it has had some, that is a wrong or an empty
  place, not a new one, and nothing is published. To move a place, copy what is in it.
- The server compares the ledger with its own copy at a start, each day, and when the part stored last is gone.
  It stores again what is missing, as after a disk was replaced, before anything new. It goes by
  the names of the parts, which have their hashes, and does not read all of them.
- An erasure is reported as complete only when its entry is stored too. If it also erases policies of
  other scopes, their entries come before its own, so they are stored by then. Until then its status is
  `recording`. Changes that are not
  yet stored are counted in the metrics, with the age of the oldest.
- That stays so if the server is started without the three places later: a checkpoint can still be there.
  It begins once the server has noted the first change or mark that was stored there. Before that, there is no checkpoint that
  could bring anything back, since none is made before all changes are stored and the server has noted
  that they are.
  `--forget-backups` ends it. Use it only once all checkpoints are deleted, which the server cannot
  check.
- **If the volume is lost while changes are pending, they are lost with it.** A restore
  can neither apply nor notice them. Whoever restores must repeat changes that were never
  confirmed. Restoring says so.

## Checkpoints
- Made at an interval, 23 hours by default so that the newest is normally less than a day old, or with `anvaydb backup`, also
  while the server runs (0023). RocksDB links its files into `checkpoint-staging`, so this takes little space and time.
  What is left of one is removed at the next start. The data directory is the server's own, so nothing else
  belongs in it. If this folder has a file with another name, the store does not open.
- Every file is copied, read back and compared by hash. The manifest is written last, and only
  once the mark covers all changes in the checkpoint. **A checkpoint without a manifest does not
  exist.**
- The hash of the manifest goes to the place of the mark, before the manifest itself. A restore trusts no
  checkpoint without it, so who can write only to the place for checkpoints can take them away but not
  change what is in them, such as who has access.
- The newest 7 are kept by default, and older ones are deleted. **Until then they still
  contain what was erased.** An erasure that is complete says nothing about backups. The
  documents of the API say so.
- None is begun before the server knows that it is the one to go on and all changes are stored outside.
  Both are checked again before it counts and before older ones are deleted. One that fails is deleted.
- If another server takes over between the last two checks and this one is then lost, its checkpoint stays.
  That does no harm: its files are from before, a restore applies the ledger of the new server to
  them, and each checkpoint of the new server counts as newer.
- S3 keeps the parts of an unfinished upload, which no list shows. The server gives such an upload up
  when a copy fails, but may not get to it if it is stopped during one, and cannot if it is killed. **A bucket needs a lifecycle rule that aborts
  incomplete multipart uploads,** or what was erased can stay there.
- One that cannot be used, because its manifest was changed, a file is missing or cut short, or it is of another copy of the store, does not count among those that are kept. It is deleted
  once it is older than all of them. Files are not read again after they were copied, so other damage shows
  only in a restore. **Try one now and then.**
- If the keys may not delete, new checkpoints are still made, with an error for each old one that stays.
- No erasure completes on the server while a checkpoint is being copied, since the
  staged files can still have the data.
- Not encrypted by the server. Use an encrypted bucket or disk.
- The indexes are not in it. They are built again from the database.

## Restoring
`anvaydb restore` makes a store in an empty folder. It never changes another store.

1. It writes the file `ISOLATED`. While that is there, or what is left of writing it, no server opens
   the store.
2. It copies the newest checkpoint, or the one that is named, and checks each file.
3. It reads the mark, then the ledger from where the checkpoint ends. The hashes must lead to the
   mark exactly. If the mark cannot be reached, or the ledger is short, behind, ahead or
   different, the store stays isolated.
4. It applies each entry: access as it was last, and erasures as they were made.
5. It makes the next mark, with a new writer. Then it removes `ISOLATED`.

A ledger can be ahead of its mark, if the server was lost between the two. Its hashes are
right then, but nothing outside the ledger confirms the last entries, and who can write there
could have added a grant. So the store stays isolated, and the message says how many changes
this is about. The message has a code for exactly what it names. `--accept-unmarked` with
that code applies them and makes the mark. If the ledger has changed since, the code does not fit any more. Entries that do not follow the mark
are left out then, and named before: a server on a copy of the same disk can have left them. If the ledger goes on in
two ways, neither is taken. Changes from a server that no mark knows count here too: then the mark is
older than the ledger, as if its place was itself restored from a backup. The log names each part that is left out.
A damaged part after the mark keeps the store isolated, unless the hash in its name shows that other
parts have all of it. So does a gap: each part after the mark must be seen to follow it, or to be of
another history.

If the marks were set back and an older server, or one on a copy of the same disk, then went on, the mark
confirms its way, and the changes of the other one lie beside it. The same is left if two copies of a disk
store a change at the same moment, since only one of them can make the mark. A restore stays isolated then too, until it is told to accept that.
What it names is lost then, so read it first: each line of a part is one change. Unless both had the
same disk, each later restore stops at the same part, until it is moved away from the ledger.

The message names what is missing or damaged. The way out is to put that object, or the right marks,
back from a copy. If there is none, and what is missing comes after the mark, move all parts from there on
away from the ledger, and withdraw and erase again what they had. If changes after the mark are
left before the damaged part, the restore also needs `--accept-unmarked` with the code that it then names. If it comes before the mark, that does not
help: only a checkpoint that already has those changes can be restored. Nothing does that by itself, since it gives up changes for good.

Running it again continues where it stopped. Nothing of the ledger is applied before all is known that
has to be accepted, so that works also after the right marks were put back.

## Two servers from one store
After a restore, the old server may still run. The mark names its writer. When a server
finds a mark of another writer, or one that its own ledger does not lead to, it stops. The same
happens to a server that was started on an old copy of its disk, since the mark is
ahead of it. A running server looks for this every 30 seconds and with each change, or later if
the place of the mark is slow. It logs that then. This goes on while the ledger is slow or cannot be reached. While the mark cannot be reached, it cannot know, and logs that. **If the mark cannot be reached at a start, the server starts all the same,** since
otherwise an outage there would stop it. It checks as soon as it can. With `--wait-for-mark` it waits (0023).

If the place of the mark was set back, as from a backup, a mark that is missing is an outage too. But if
the newest one left is of another server, it stops. That can also be the one from before its own
restore. Nothing there tells the two apart, and a start fails in both cases too. Put the missing marks
back then; a restore works as well, but loses all events since its checkpoint. If the newest one left is
of the server itself, it stores nothing more outside until it is started again, and goes on from
there.

## Limits
- An erasure hides events that the checkpoint has. For one that was captured after the
  checkpoint and then erased, the content is not there. If its sender repeats it, it is stored
  as a new event.
- If a correction came after the checkpoint and was then erased, the value that it replaced is
  back. The ledger does not know what an erased event was about.
- What a server stores after a restore has replaced it is not restored, with a warning. If the marks were set
  back meanwhile, that server did not know, and reported such changes as stored.
- The newest checkpoint is the one with the latest time, by the clock of the server.
- If two places are one folder behind a link, and its disk does not answer during a start, the server
  starts with them. The next start that gets an answer refuses.
- A link to a folder that does not exist yet is not followed when the places are compared. The next start
  after it was made refuses.
- Changes made while a server stops may be stored outside only at its next start.
- After a restore, the status of such an erasure says that it covers 0 events.
- Two servers from one copy of the disk are told apart only once one of them has a change of access or an
  erasure. Until then, both can store events. If both make checkpoints then, one can delete an older one
  that the other is just completing. Its own is newer and stays.
- All that was captured after the checkpoint is lost. There is no restore to a point in time.
- Every entry and mark is kept for good. Each is small.
- Whoever can write to all three places can forge a history.

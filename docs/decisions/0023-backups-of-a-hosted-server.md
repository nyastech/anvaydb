# 0023: Backups of a hosted server

Status: accepted. Tested by V12d with a stand-in for S3 on one machine. **Real S3 was not tried.**

A service that runs AnvayDB for its customers gives each server keys that end after an hour. It wants a checkpoint before it
changes something, has to see whether backups work, and may start a machine with an old disk by mistake.

## Keys that end
- **`ANVAY_BACKUP_S3_KEYS_FILE` names a file with the keys of that place,** and so do `ANVAY_LEDGER_S3_KEYS_FILE` and
  `ANVAY_MARK_S3_KEYS_FILE`. It is JSON as AWS writes it: `AccessKeyId`, `SecretAccessKey` and `SessionToken`. Everything else in it
  is ignored, also when the keys end.
- **It is read for each request,** so new keys count at once, also in the middle of a checkpoint. Looking only at the time of the
  file could miss a change, and reading it costs nothing beside a request.
- Whoever writes it should write another file and rename it, and do so while the old keys are still valid.
- **If it cannot be used, the last keys from it go on,** with a warning. At a start there may be none yet. That is an outage like any
  other, and not a wrong setting, since the program that writes them can start later.
- Keys in both the file and the environment are refused. Nobody could tell which count. The region still comes from the environment.
- The server never asks the machine for its keys. All three places would have the same then.

## A checkpoint now
- **`anvaydb backup` also works while the server runs.** It asks through the socket of decision 0019, and waits. The server makes the
  checkpoint with its own places and settings, so the command needs none.
- **It has all that was confirmed before the command.** If one is being made already, another one follows. Commands that wait at the same
  time share it.
- If it fails, the command says why. The next command does not wait for the 5 minutes that the server leaves by itself.
- If only older ones cannot be deleted, the checkpoint counts and the command succeeds, with an error in its log. The state has
  it under `deletion`. Keys that may not delete must not keep a service from making one.
- It goes on if the command is stopped. It counts among the newest 7, and the next one is due an interval later.

## The state
`anvaydb backup-state` shows one line of JSON while the server runs:

| Field | What it says |
|---|---|
| `newest_checkpoint`, `newest_checkpoint_age_seconds` | When the newest one was made that can be used. Nothing if there is none, or if that is not known yet |
| `checkpoint_under_way_since` | Since when one is being made |
| `pending` | How many changes are not stored outside, and since when |
| `last_confirmed` | When it was last certain that no other copy of the store has taken over. It looks every 30 seconds |
| `failures` | For `checkpoint`, `deletion` of older ones, `ledger` and `mark`, the last failure, until that works again |
| `waits_for_mark` | Whether it waits before it serves, as below |
| `makes_checkpoints` | Whether it has a place for them |

`ledger` is about storing changes, so it also has failures of the mark that keep them from being stored.

Without any place outside, or without a server, the command fails and says so instead of showing JSON.

## A start that waits
- By default a server starts although the mark cannot be reached (0013). Otherwise an outage there would stop it. **With
  `--wait-for-mark` it serves nobody until it is certain** that no other copy of its store has taken over, and tries until then.
- It does not end, since keys and the network can come later. It ends if another copy has taken over, or if it is told to stop.
- Meanwhile no client can connect, and no access can be changed. `backup-state` answers and has the reason.
  If the server could not make its socket, for example since the path of the folder is too long, only its log has the reason.
- It is only about the start. A server that runs goes on through an outage, as before.
- The address is taken all the time, also from another server that waits.
- **No server lets clients connect any more while it opens its store or waits for the mark.** They waited before, without knowing for
  what. A moment can still pass between the first connection and the first answer, so look at `/v1/admin/ready` and not at the connection.

## Not changed
- Files of a checkpoint are still sent without "create only". A service that protects a bucket from overwrites can do that for the
  ledger and the mark, where nothing is ever replaced or deleted.
- After a failed write, such as on a full disk, a server still refuses all further writes until it is started again (0014). If it ended by
  itself, it would start again and again on a full disk, and nobody could read either.

## Limits
- Keys that end during a request fail that request. A checkpoint fails with it, and is tried again.
- A checkpoint cannot be stopped, except with the server.
- The stand-in looks at keys but checks no signature.
- Earlier releases ignore `ANVAY_WAIT_FOR_MARK` without an error, and do not start if a bucket has its keys only in a file.

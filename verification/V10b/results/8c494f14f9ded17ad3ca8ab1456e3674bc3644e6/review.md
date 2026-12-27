# V10b review

Decision: PASS

Commit tested: 8c494f1

All cases pass. 200 seeded histories of captures, facts, erasures, grants, credentials and
checkpoints were each restored from a checkpoint, with 1,687 erasures and changes of access after the
checkpoints. Every answer equalled that of an independent model. No erased event and no withdrawn
access came back.

Those places were folders. The tests that use the three places also ran on a small S3 stand-in, with 50 of the
histories. Not run there: what is about folders or settings, and the tests that start the server. **No real
S3 service was used.** The stand-in has no lists of several pages and checks no signatures. The time that a restore takes and the costs of a backup are left
to V11, as the acceptance says.

`isolated` in the manifest refers to the machine during the tests, see "Machine".

## Everything else, measured again
The server had no places for backups here. The merge gate checks only the erasures, which are recorded for V10a
and were measured on the tested commit. **All in this table was measured on d059f7b, an earlier commit of this
step.** The code of the server that changed since is only that of backups and restores, which does not run without
such places.

| Measured | Before | Now | Limit |
|---|---|---|---|
| Capture at 5 per second, median p95 (before: phase 3) | 5.7 ms | 6.3 ms | 20 ms |
| Text recall, median p95 | 5.5 ms | 5.7 ms | 100 ms |
| Text recall, p99 | 7.1 ms | 7.0 ms | 1,200 ms |
| Hybrid recall, median p95 | 150.3 ms | 149.9 ms | 200 ms |
| Batch of seven scopes, median p95 | 184.0 ms | 181.8 ms | 350 ms |
| Recall with beliefs and episodes, median p95 | 8.4 ms | 9.3 ms | 100 ms |
| Capture of a review, median p95 | 8.6 ms | 8.9 ms | 20 ms |
| Failed requests, and results from outside the scopes | 0 | 0 | 0 |
| Changed text results on 2,000 frozen queries | 0 | 0 | 0 |

"Before" is phase 6c (e5f76f3) where nothing else is said. Recall with beliefs took 9.2 ms in phase 6b.

In the full run at full speed, the server took up to 393 MiB. The full record of phase 3 has at most 83 MiB. So
phase 6c (96d6ed9) and d059f7b were measured in turns, five times each, with 10,000 captures and
no duplicates. This was a run of its own, with the services on:

| Clients | Captures per second, before and now | p95 | Peak memory, median, MiB | Range |
|---|---|---|---|---|
| 8 | 303 and 304 | 30.7 and 30.9 ms | 347 and 112 | 108 to 365, and 107 to 344 |
| 32 | 302 and 300 | 115.4 and 115.8 ms | 338 and 363 | 326 to 359, and 333 to 423 |

So the high memory was there before this phase. With 32 clients, it may have grown a little; the ranges
overlap, and five runs do not settle it. There is no limit for it in the acceptance. It is looked at in phase 8.
The program grew from 26.8 to 32.1 MB, probably because of the library for S3.

## Machine
Measured on 2026-12-27 on the reserved development machine under decisions 0004 and
0006, not on a dedicated one: 4 ARM64 CPUs, 15 GiB of usable memory, network block
storage. PostgreSQL, Docker and the update timers were stopped. Processes outside the test, measured
every 10 seconds, averaged at most 0.3% of the CPU over any minute during the tests of this commit. In
the earlier run on d059f7b that was so too, except while captures were measured: checks of an earlier pull
request then ran on the machine, with up to 3.7% over a minute. Available memory stayed above
9.6 GiB. Up to 21 KiB per second were swapped in the earlier run, and 0.8 in this one.

## Review
Three separate Claude agents, which did not write the code, looked at this step. Two looked four times each, the
second only at restores and at what stores the ledger and checkpoints. The third looked twice at what changed after
that. Codex reviewed it in 36 passes, and CodeRabbit reviewed the pull request at an earlier commit. No
second person reviewed it (decision 0006). This record was written by an AI assistant (Claude).

- **Claude:** 13 main findings at first, all fixed. Later looks found more in the fixes. The most serious:
  a restore named only some of the changes that it would leave out. The last looks found nothing that has
  to be fixed before a merge, and two small points for the next part.
- **CodeRabbit:** 10 findings. 8 are fixed and two left for the next part. The most important: an earlier
  record of this step said that all cases pass, although only some had run on the S3 stand-in. That record
  was removed. A test of a withdrawn token also proved nothing, since the start of the demo withdrew it.
- **Codex:** 88 findings. 76 are fixed, 10 rejected, and one, raised twice, is left for the next part. The most
  serious: a checkpoint could be made before the store had noted that it is backed up. Started without its
  places, the server then completed erasures by itself, which that checkpoint would undo. We had rejected this
  twice, wrongly. Others: a restore that was told to accept changes after the mark could report success without the last of
  them, which could undo an erasure; who could write only to the place for checkpoints could have changed
  who has access; and marks that were set back could hide what a copy of the same disk had withdrawn.
  Some of these came from earlier fixes. The last pass was of the commit before the tested one, which only
  corrects a sentence in 0013. It had the one that is left, and one that was rejected before.

Rejected, with reasons:
- **A proof of ownership in each checkpoint.** A replaced server can leave one in the last moment. Its files
  are from before, the ledger of the new server applies to them, and later checkpoints count as newer. A
  test covers this.
- **Refusing two prefixes in one bucket.** They are accepted as two folders on one disk are. 0013 says so.
- **A mark of ownership in `checkpoint-staging`** (raised three times). The folder is in the server's own data
  directory, and is removed only if everything directly in it has one of our names. A mark lost in a
  crash would keep the server from starting.
- **Looking again whether places are apart if a disk did not answer at the start.** That
  takes a wrong setting and a disk that hangs at once. The next start that gets an answer refuses. 0013 says so.
- **Files of others in the folder of a restore that was cut off.** We mark that folder as ours, and no server
  opens it.
- **A checkpoint that another copy of the disk deletes while it is being completed.** The one that deletes has just
  completed a newer one, which stays. 0013 says so.
- **To look at the whole ledger before the mark of an interrupted try is noted.** The mark was made only once the
  ledger had the change. Its later loss is the same as after any other change, and is repaired.
- **To send empty files to S3 in another way.** `object_store` sends an empty part for them.

Left for the next part. None of them loses a change without a word:
- A restore refuses if a part of the ledger is lost, although others that overlap have all that was in it.
- A part that was stored again after a loss can go again, after a failed sync and then a power loss. The daily
  comparison finds that.
- `--accept-unmarked` accepts what is there when it runs. If the ledger changed since the refusal, that can be more
  than the refusal named.
- If two servers on copies of one disk make checkpoints at once, the newest can lack files. A restore then stops, and
  an older one has to be named.
- If the newest checkpoint does not fit the ledger, the message does not say that an older one can be named.

## Known limits
- Not tested: the time limits, disks that hang, very long lists, and which thread some calls run on.
- The other limits are in decision 0013. The main one: what was captured after the checkpoint is lost,
  and so are changes of access and erasures that were still pending when the server was lost.

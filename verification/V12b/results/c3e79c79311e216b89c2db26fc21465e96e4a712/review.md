# V12b review

Decision: PASS

Commit tested: c3e79c7

All cases pass. No limit was changed after a measurement. **This ran in local Docker. It says nothing about a hosted
installation.** "Another disk" is another folder on the same disk, and the backups are in folders, not in buckets.

| Measured | Result | Limit |
|---|---|---|
| Cycles | 5 | 5 |
| Events that were confirmed | 2,828 | at least 2,001 |
| Confirmed events that are lost | 0 | 0 |
| Confirmed events sent again after a change, an import or a restore | 225 | at least 100 |
| Events stored twice | 0 | 0 |
| Events that another host tells differently after an export | 0 | 0 |
| Other checks that failed | 0 of 30 | 0 |
| Longest time without the server for one change | 4,053 ms | 60,000 ms |
| Most disk space, while stopped. A server that runs reserves about 70 MiB more for its log | 9.2 MiB | none |

The times are for a small store. A backup and a copy take longer the more there is.

**To see whether the test notices mistakes,** four were built in, one at a time: no keys against repetition, no memory limit, a
folder that Docker makes where the disk is missing, and the newest checkpoint instead of the chosen one. All were noticed.

**This is the fourth measurement.** The first passed, but its record was refused, since the name of the test did not list each case.
The second ended in the fourth cycle, because the test counted the disk space while the server removed old files of its
index. Now it counts while the server is stopped. The
third passed. After it, comments of CodeRabbit changed the test and the guide. No event was lost in any of them.

## Not tested
- Hosted Nyas, a real block volume, a restart of the machine, and a proxy with TLS.
- Real buckets. Backups to them were tested with an imitation in V10b.
- Going back over a change of the format. There has been none since the release.
- A network file system, or a volume that two machines have at once.

## Review
A separate Claude agent, which did not write this, reviewed it once and followed the guide by hand. Codex then reviewed it
four times. No second person reviewed it (decision 0006). This record was written by an AI assistant (Claude).

- **Claude:** 11 findings, all fixed. The most important: after an upgrade that has to be undone, the guide led to the wrong
  checkpoint, and it did not say to look whether backups work at all.
- **Codex:** 7 findings, all fixed. Most were about what the test did not notice. The last one: `./bolt lifecycle` was not
  connected, so the check on GitHub would always have failed. The last review found nothing.
- **CodeRabbit:** 5 findings, all fixed. The most important: the guide started the server also after a restore that failed, which
  could make an empty store.

## Machine
Measured on 2026-12-29 on the reserved development machine (decisions 0004 and 0006). PostgreSQL and the update timers were
paused. Docker ran, since the test needs it.

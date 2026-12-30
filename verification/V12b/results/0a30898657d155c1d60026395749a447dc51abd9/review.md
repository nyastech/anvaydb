# V12b review

Decision: PASS

Commit tested: 0a30898

All cases pass. No limit was changed after a measurement. **This ran in local Docker. It says nothing about a hosted
installation.** "Another disk" is another folder on the same disk, and the backups are in folders, not in buckets.

| Measured | Result | Limit |
|---|---|---|
| Cycles | 5 | 5 |
| Events that were confirmed | 2,842 | at least 2,001 |
| Confirmed events that are lost | 0 | 0 |
| Confirmed events sent again after a change, an import or a restore | 225 | at least 100 |
| Events stored twice | 0 | 0 |
| Events that another host tells differently after an export | 0 | 0 |
| Other checks that failed | 0 of 30 | 0 |
| Longest time without the server for one change | 4,201 ms | 60,000 ms |
| Most disk space, while stopped. A server that runs reserves about 70 MiB more for its log | 9.1 MiB | none |

The times are for a small store. A backup and a copy take longer the more there is.

**To see whether the test notices mistakes,** four were built in, one at a time: no keys against repetition, no memory limit, a
folder that Docker makes where the disk is missing, and the newest checkpoint instead of the chosen one. All were noticed.

**The test is the same as in the record before.** It ran again because the evidence of the phase that is open has to be for the
exact files. The version is now 0.1.0-alpha.2, and nothing else in the server changed. The guide now
says that this is for synthetic data only until a release says otherwise, and where the code for `--accept-unmarked` comes from.
The test does not use that option.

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
  connected, so the check on GitHub would always have failed. Its fourth review found nothing.
- **CodeRabbit:** 8 findings, all fixed, the last three after the first record: two in the guide, and the look for a refused
  write. The most important: the guide started the server also after a restore that failed, which could make an empty store. A ninth finding, about `--accept-unmarked`, is fixed since, and so is a tenth, about what to do if a moved file of the ledger is still needed.

## Machine
Measured on 2026-12-30 on the reserved development machine (decisions 0004 and 0006). PostgreSQL and the update timers were
paused. Docker ran, since the test needs it.

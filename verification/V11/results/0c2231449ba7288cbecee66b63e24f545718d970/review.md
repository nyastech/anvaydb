# V11 review

Decision: PASS

Commit tested: bb2ee1c, recorded on 0c22314, which has the same files on top of the merged phase 7a

All cases pass. V11-06 to V11-10 ran in containers, with small disks in memory that were really full, on the same
commit just before the services were stopped. The other cases are part of the test suite.

A store with 100,000 events and 20,000 facts in 100 scopes was backed up, 1,000 events were erased, and the store
was lost and restored. This was done five times.

| Measured | Result | Limit |
|---|---|---|
| Slowest recovery, up to a search over a complete index | 24.4 s | 15 min |
| of that, `anvaydb restore` itself | 0.9 s | |
| Age of the newest checkpoint: the interval and the time to make one | 23.0 h | 24 h |
| Most written to the new disk, in sizes of the checkpoint (34 MiB) | 2.07 | 3 |
| Most reserved by RocksDB for its log | 78 MiB | 100 MiB |
| Most disk in all | 138 MiB | |
| Records, events or facts that differ from those of the lost store | 0 | 0 |
| Erased events that came back | 0 | 0 |

- **The limit for the disk was changed after a trial.** It was three times the checkpoint for everything. The trial
  took 4.1 times, because of the space that RocksDB reserves. That does not grow with the store, so it got a
  limit of its own. The source plan sets none.
- **The default interval between checkpoints was changed from 24 to 23 hours,** since the newest was otherwise a little
  older than a day before the next was complete.
- The places were folders on the same disk. **With S3, the time to copy comes on top.** It was not measured.
- The age is computed from the default interval and the measured time. No server ran for a day.

## Machine
Measured on 2026-12-27 on the reserved development machine under decisions 0004 and 0006, not on a dedicated
one: 4 ARM64 CPUs, 15 GiB of usable memory, network block storage. The manifest says `isolated` in that sense
only. PostgreSQL, Docker and the update timers were stopped. Processes outside the test averaged at most
0.2% of the CPU over any minute, measured every 10 seconds. Available memory stayed above 9.9 GiB. Up to 4.6 MiB per
second were swapped while the tests were built and run, and at most 72 KiB per second during the benchmarks.

## Review
A separate Claude agent, which did not write the code, looked at the whole step once. Codex then reviewed it in
7 passes. The first of these was of an earlier state with only the follow-ups of V10b. No second person
reviewed it (decision 0006). This record was written by an AI assistant (Claude).

- **Claude:** 13 findings, all valid. 11 are fixed. Two are left, see below. It found no way for a restore to bring back
  erased data or access. The most important: the benchmark did not count facts, and the code for
  `--accept-unmarked` was so short that who can write to the ledger could have made two contents with one code.
- **Codex:** 13 different findings. 11 are fixed and two rejected. Two were about restores that could take very long with
  a ledger that is damaged or overlaps a lot. The others were about the benchmark and its checks, such as
  two wrong answers that made up for each other.
- **The tests of this step found a fault too.** A restore that began on a full disk left a folder in which a server
  made a new, empty store. The server now refuses it.

Rejected, with reasons:
- **A deadline for the start of a server in the benchmark** (raised twice). All benchmarks start it like this. One that
  hangs gives no result, so it cannot pass.
- **To end the time of a recovery only when known records are found.** The server answers no search before its index is
  complete. Records are looked for right after, and one that is missing fails the gate.

## Known limits
- A restore that is killed in its first moment, before it has marked the folder, leaves one in which a server makes a new
  store. Decision 0014 says so.
- The 5 seconds before the model is asked now include finding out who asks. No test makes that slow.
- If two servers on copies of one disk make checkpoints at once, the newest can lack files. A restore then stops,
  and an older one has to be named.
- Not tested: a disk that hangs, a real S3 service, and lists of several pages.

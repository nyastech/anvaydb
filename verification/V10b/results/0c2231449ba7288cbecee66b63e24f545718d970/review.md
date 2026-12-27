# V10b review

Decision: PASS

Commit tested: bb2ee1c, recorded on 0c22314, which has the same files on top of the merged phase 7a

V11 changed how a restore finds its way through the ledger and what `--accept-unmarked` takes, so V10b was tested
again. The record of 8c494f1 has what is not repeated here: the reviews and the known limits.

All cases pass. 200 seeded histories were restored, with 1,687 erasures and changes of access after the checkpoints.
Every answer equalled that of an independent model. No erased event and no withdrawn access came back. 50 of the
histories also ran on a small S3 stand-in. **No real S3 service was used.**

Of what that record left for later, these are done:
- A restore goes on if a part of the ledger is lost and others that overlap have all that was in it.
- After a part is stored again, its folder is synced too. No test shows that by itself.
- `--accept-unmarked` takes a code from the refusal, and accepts only what that named.
- The message for a checkpoint that does not fit says that an older one can be named.

## Machine
Measured on 2026-12-27 on the reserved development machine under decisions 0004 and 0006, not on a dedicated
one: 4 ARM64 CPUs, 15 GiB of usable memory, network block storage. The manifest says `isolated` in that sense
only. PostgreSQL, Docker and the update timers were stopped. Processes outside the test averaged at most
0.2% of the CPU over any minute, measured every 10 seconds. Available memory stayed above 9.9 GiB. Up to 4.6 MiB per
second were swapped while the tests were built and run, and at most 72 KiB per second during the benchmarks.

## Review
See the review of V11. No second person reviewed it (decision 0006). This record was written by an AI assistant
(Claude).

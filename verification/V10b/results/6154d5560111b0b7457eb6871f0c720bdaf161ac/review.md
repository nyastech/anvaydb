# V10b review

Decision: PASS

Commit tested: 6154d55

V12a changed the storage, so V10b was tested again. The records of 8c494f1 and 0c22314 have what is not
repeated here: the reviews and the known limits.

All cases pass. 200 seeded histories were restored, with 1,687 erasures and changes of access after the checkpoints.
Every answer equalled that of an independent model. No erased event and no withdrawn access came back. 50 of the
histories also ran on a small S3 stand-in. **No real S3 service was used.** Each restored store was then also
exported and imported.

## Machine
Measured on 2026-12-27 on the reserved development machine under decisions 0004 and 0006, not on a dedicated
one: 4 ARM64 CPUs, 15 GiB of usable memory, network block storage. The manifest says `isolated` in that sense
only. PostgreSQL, Docker and the update timers were stopped. Processes outside the test averaged at most
0.2% of the CPU over any minute, measured every 10 seconds. Available memory stayed above 10.3 GiB, and at
most 2 KiB per second were swapped. The host of the machine took up to 3% of the CPU for at most 10 seconds at a time.

## Review
See the review of V12a. No second person reviewed it (decision 0006). This record was written by an AI assistant
(Claude).

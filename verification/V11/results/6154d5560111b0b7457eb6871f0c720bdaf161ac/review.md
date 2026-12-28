# V11 review

Decision: PASS

Commit tested: 6154d55

V12a changed the storage and the benchmark that V11 shares, so V11 was tested and measured again. The record of
0c22314 has what is not repeated here: the reviews and the known limits.

All cases pass. V11-06 to V11-10 ran in containers, with small disks in memory that were really full, on the same
commit just before the services were stopped.

A store with 100,000 events and 20,000 facts in 100 scopes was backed up, 1,000 events were erased, and the store
was lost and restored. This was done five times.

| Measured | Phase 7b | Now | Limit |
|---|---|---|---|
| Slowest recovery, up to a search over a complete index | 24.4 s | 24.4 s | 15 min |
| Age of the newest checkpoint: the interval and the time to make one | 23.0 h | 23.0 h | 24 h |
| Most written to the new disk, in sizes of the checkpoint | 2.07 | 2.10 | 3 |
| Most reserved by RocksDB for its log | 78 MiB | 78 MiB | 100 MiB |
| Records, events or facts that differ from those of the lost store | 0 | 0 | 0 |
| Erased events that came back | 0 | 0 | 0 |

- **What RocksDB reserves varies, and can come close to its limit.** An earlier measurement of this step, on e6ba243,
  saw 98 MiB in one of five runs, and 74 MiB in the others. It depends on when the log changes to a new file.
- The places were folders on the same disk. **With S3, the time to copy comes on top.** It was not measured.
- The age is computed from the default interval and the measured time. No server ran for a day.

An import no longer removes what an unfinished restore has copied to the same folder. Two findings about phase 7b that came after its measurement are fixed: a damaged part of the ledger is read once
instead of once for each part that overlaps it, and a checkpoint of a newer version is refused with its version
in the message also if that version renamed the field for the server.

## Machine
Measured on 2026-12-27 on the reserved development machine under decisions 0004 and 0006, not on a dedicated
one: 4 ARM64 CPUs, 15 GiB of usable memory, network block storage. The manifest says `isolated` in that sense
only. PostgreSQL, Docker and the update timers were stopped. Processes outside the test averaged at most
0.2% of the CPU over any minute, measured every 10 seconds. Available memory stayed above 10.3 GiB, and at
most 2 KiB per second were swapped. The host of the machine took up to 3% of the CPU for at most 10 seconds at a time.

## Review
See the review of V12a. No second person reviewed it (decision 0006). This record was written by an AI assistant
(Claude).

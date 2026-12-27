# V10a review

Decision: PASS

Commit tested: 6154d55

V12a changed what is stored with a vote and how an erasure reads it, so V10a was measured again, without places for
backups. The records of 4dbf1bb and 2700b3e have what is not repeated here: the reviews and the known limits.

All cases pass. After 5,000 seeded captures, fact changes and erasures, every answer equalled that of an
independent model. Each of five runs held 100,000 events and 20,000 facts in 100 scopes, and took 5 captures and
20 recalls per second from 16 clients during 200 erasures of 1 event, 20 of 100 and one of 10,000.

| Measured | Phase 7b | Now | Limit |
|---|---|---|---|
| Acknowledging 1 event, median p95 | 9.0 ms | 9.5 ms | 20 ms |
| Acknowledging 100 events, median p95 | 9.9 ms | 9.0 ms | 100 ms |
| Acknowledging 10,000 events, slowest | 113 ms | 107 ms | 1 s |
| Completing 10,000 events, slowest | 67 s | 69 s | 2 min |
| Capture meanwhile, median p95 | 10.9 ms | 10.4 ms | 20 ms |
| Recall meanwhile, median p95 | 7.3 ms | 6.9 ms | 100 ms |
| Erased events returned after an acknowledgement | 0 | 0 | 0 |
| Failed requests | 0 | 0 | 0 |

## Machine
Measured on 2026-12-27 on the reserved development machine under decisions 0004 and 0006, not on a dedicated
one: 4 ARM64 CPUs, 15 GiB of usable memory, network block storage. The manifest says `isolated` in that sense
only. PostgreSQL, Docker and the update timers were stopped. Processes outside the test averaged at most
0.2% of the CPU over any minute, measured every 10 seconds. Available memory stayed above 10.3 GiB, and at
most 2 KiB per second were swapped. The host of the machine took up to 3% of the CPU for at most 10 seconds at a time.

## Review
See the review of V12a. No second person reviewed it (decision 0006). This record was written by an AI assistant
(Claude).

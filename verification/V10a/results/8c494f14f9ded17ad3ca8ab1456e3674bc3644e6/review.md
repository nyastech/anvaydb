# V10a review

Decision: PASS

Commit tested: 8c494f1

V10b writes an entry in a ledger with each erasure, and lets no erasure complete before that is stored
outside, if there are places for it. So V10a was measured again, here without such places. The records of
4dbf1bb and 2700b3e have what is not repeated here: the reviews and the known limits.

All cases pass. After 5,000 seeded captures, fact changes and erasures, every answer
equalled that of an independent model. Each of five runs held 100,000 events and
20,000 facts in 100 scopes, and took 5 captures and 20 recalls per second from 16
clients during 200 erasures of 1 event, 20 of 100 and one of 10,000.

| Measured | Phase 6c | Now | Limit |
|---|---|---|---|
| Acknowledging 1 event, median p95 | 9.3 ms | 9.2 ms | 20 ms |
| Acknowledging 100 events, median p95 | 8.8 ms | 9.4 ms | 100 ms |
| Acknowledging 10,000 events, slowest | 137 ms | 130 ms | 1 s |
| Completing 10,000 events, slowest | 68 s | 70 s | 2 min |
| Capture meanwhile, median p95 | 10.0 ms | 10.2 ms | 20 ms |
| Recall meanwhile, median p95 | 6.8 ms | 6.6 ms | 100 ms |
| Erased events returned after an acknowledgement | 0 | 0 | 0 |
| Failed requests | 0 | 0 | 0 |

## Machine
Measured on 2026-12-27 on the reserved development machine under decisions 0004 and
0006, not on a dedicated one: 4 ARM64 CPUs, 15 GiB of usable memory, network block
storage. The manifest says `isolated` in that sense only. PostgreSQL, Docker and the
update timers were stopped. Processes outside the test averaged at most 0.3% of the CPU over any
minute, measured every 10 seconds. Available memory stayed above 9.6 GiB. At most 0.8 KiB per second
were swapped.

## Review
See the review of V10b. No second person reviewed it (decision 0006). This record was written by an AI
assistant (Claude).

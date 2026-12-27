# V10a review

Decision: PASS

Commit tested: e5f76f3, recorded on 7bcae43, which has the same files on top of the merged phase 6b

V08b adds suggested reviews and changes nothing about beliefs or erasures. V08a and V10a
were measured again because they belong to the same phase. The record of 2700b3e has
what is not repeated here: the comparison of captures and memory with phase 6a, the
reviews and the known limits.

Erasing events was accepted in phase 6a on 4dbf1bb. V08a adds votes, beliefs and policies
that an erasure must remove too, so everything was measured again.

All cases pass. After 5,000 seeded captures, fact changes and erasures, every answer
equalled that of an independent model. Each of five runs held 100,000 events and
20,000 facts in 100 scopes, and took 5 captures and 20 recalls per second from 16
clients during 200 erasures of 1 event, 20 of 100 and one of 10,000. These events are not
reviews; erasing reviews is covered by the tests and the model of V08a.

| Measured | Phase 6a | Now | Limit |
|---|---|---|---|
| Acknowledging 1 event, median p95 | 9.0 ms | 9.3 ms | 20 ms |
| Acknowledging 100 events, median p95 | 9.3 ms | 8.8 ms | 100 ms |
| Acknowledging 10,000 events, slowest | 85 ms | 137 ms | 1 s |
| Completing 10,000 events, slowest | 67 s | 68 s | 2 min |
| Capture meanwhile, median p95 | 10.1 ms | 10.0 ms | 20 ms |
| Recall meanwhile, median p95 | 6.9 ms | 6.8 ms | 100 ms |
| Erased events returned after an acknowledgement | 0 | 0 | 0 |
| Failed requests | 0 | 0 | 0 |

The slowest acknowledgement of 10,000 events was in one run of five; the others took 97 to
107 ms, as in the three rounds of V08a before. What caused the slow one is not known. In phase
6a they took 78 to 85 ms. A likely cause of that rise, which was not measured, is that each
erased event is now also checked for a vote.

Text and hybrid recall were run again too. See the review of V08b.

## Machine
Measured on 2026-12-26 on the reserved development machine under decisions 0004 and
0006, not on a dedicated one: 4 ARM64 CPUs, 15 GiB of usable memory, network block
storage. The manifest says `isolated` in that sense only. PostgreSQL, Docker and the
update timers were stopped. Processes identified as outside the test averaged at most 0.2% of
the CPU over any minute, measured every 10 seconds. Available memory stayed above 10 GiB,
without swapping.

## Review
See the review of V08b for the changes since then. No second person reviewed them
(decision 0006). This record was written by an AI assistant (Claude).

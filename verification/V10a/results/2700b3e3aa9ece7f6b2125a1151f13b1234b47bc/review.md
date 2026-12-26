# V10a review

Decision: PASS

Commit tested: babe2a5, recorded on 2700b3e, which only drops older evidence of this branch

The section "Recall and capture against phase 6a" was measured on 5fa2e22, and not again. The
commits after it fix what the review of the pull request found (see "Review"). They touch
rare paths: a repeated capture, the note of an erasure before its purge, and beliefs with very
many reviews. All tests and the gated benchmarks were then run again. Two earlier runs, on 5fa2e22
and 1423f17, had met all limits as well, with similar figures.

Erasing events was accepted in phase 6a on 4dbf1bb. V08a adds votes, beliefs and policies
that an erasure must remove too, so everything was measured again.

All cases pass. After 5,000 seeded captures, fact changes and erasures, every answer
equalled that of an independent model. Each of five runs held 100,000 events and
20,000 facts in 100 scopes, and took 5 captures and 20 recalls per second from 16
clients during 200 erasures of 1 event, 20 of 100 and one of 10,000. These events are not
reviews; erasing reviews is covered by the tests and the model of V08a.

| Measured | Phase 6a | Now | Limit |
|---|---|---|---|
| Acknowledging 1 event, median p95 | 9.0 ms | 9.0 ms | 20 ms |
| Acknowledging 100 events, median p95 | 9.3 ms | 9.5 ms | 100 ms |
| Acknowledging 10,000 events, slowest | 85 ms | 104 ms | 1 s |
| Completing 10,000 events, slowest | 67 s | 68 s | 2 min |
| Capture meanwhile, median p95 | 10.1 ms | 10.6 ms | 20 ms |
| Recall meanwhile, median p95 | 6.9 ms | 7.0 ms | 100 ms |
| Erased events returned after an acknowledgement | 0 | 0 | 0 |
| Failed requests | 0 | 0 | 0 |

The slowest acknowledgement of 10,000 events rose by 23%. All 15 runs of
the three rounds were between 98 and 107 ms (before: 78 to 85), so this is not chance. A likely cause, which
was not measured, is that each erased event is now also checked for a vote.

## Recall and capture against phase 6a
The workloads of V09a, V09b and V03a, run again. The merge gate does not check these.

| Measured | Phase 6a | Now | Limit |
|---|---|---|---|
| Text recall, median p95 | 6.2 ms | 5.9 ms | 100 ms |
| Text recall, p99 | 7.4 ms | 7.3 ms | 1,200 ms |
| Hybrid recall, median p95 | 149.3 ms | 150.1 ms | 200 ms |
| Batch of seven scopes, median p95 | 181.4 ms | 181.9 ms | 350 ms |
| Hybrid recall and batch, p99 | 192 ms | 192 ms | 1,200 ms |
| Capture during hybrid recall, median p95 | 8.7 ms | 8.7 ms | 20 ms |
| Failed recalls and results from outside the scopes | 0 | 0 | 0 |
| Changed text results on 2,000 frozen queries | 0 | 0 | 0 |

Captures, medians of five short paired runs against phase 6a (8d968ec). These events
are not reviews. Both servers have the provider where there is one.

| Clients, duplicates | Throughput | p95 | Peak memory, MiB | With provider: throughput | p95 | Peak memory, MiB |
|---|---|---|---|---|---|---|
| 16, fixed 5 per second | 0% | -2% | 76 to 77 | 0% | -2% | 78 to 77 |
| 1, none | 0% | -5% | 98 to 99 | +1% | -6% | 106 to 106 |
| 1, 50% | +1% | -2% | 96 to 101 | -2% | +2% | 103 to 106 |
| 8, none | 0% | 0% | 163 to 159 | +1% | +1% | 114 to 159 |
| 8, 50% | 0% | -2% | 136 to 101 | -1% | 0% | 134 to 142 |
| 32, none | 0% | -2% | 185 to 186 | 0% | +1% | 181 to 190 |
| 32, 50% | 0% | 0% | 137 to 137 | 0% | -1% | 152 to 159 |

With a provider, 8 clients and no duplicates, median peak memory was 39% higher in the
five pairs, beyond the plan's limit of 10%. Runs of both versions either stay near 110
MiB or climb to 145 to 195, as in phase 6a, so five are too few to compare. Both 8-client
cases with a provider were therefore repeated in 24 pairs, with PostgreSQL and Docker
running:

| Duplicates | Median, MiB | Highest, MiB |
|---|---|---|
| none | 175 to 177 (+1%) | 196 to 196 |
| 50% | 138 to 144 (+4%) | 158 to 158 |

So peak memory did not clearly rise. The cause of the climb is known from phase 6a: the
C library's allocator keeps freed memory. Limiting it is left for later.

## Machine
Measured on 2026-12-26 on the reserved development machine under decisions 0004 and
0006, not on a dedicated one: 4 ARM64 CPUs, 15 GiB of usable memory, network block
storage. The manifest says `isolated` in that sense only. PostgreSQL, Docker and the
update timers were stopped, except during the 24 pairs of memory runs.

Load was logged every 10 seconds in all runs. Processes identified as outside the test averaged at
most 0.8% of the CPU over any minute (limit 10%). CPU time that matched no process is
not in that figure. Available memory stayed above 10 GiB, with next to no swapping (at
most 1.2 KiB per second).

## Review
The code of erasures was reviewed again with V08a, by a separate Claude agent, by
Codex and by CodeRabbit. See the review of V08a for what was found, fixed
and not acted on. The reviews of phase 6a are in the record of 4dbf1bb. No second person
reviewed this change (decision 0006). This record was written by an AI assistant (Claude).

The limits listed in the record of 4dbf1bb still hold.

# V09b review

Decision: PASS

Commit tested: 83c70d6cc8ea9fbf3543f86421541ff20b785930
Measured on: a4a41ddef2a074c6d27ae00c0a980e43fa10ef18, which has exactly the same files. The
commits were moved onto main after the measurement.

All cases pass. Each of five runs held 100,000 events in 100 workspaces and took
20 recalls, 5 batches of seven scopes and 5 captures per second from 16 clients.
The test provider took 100 ms per call, which is included below.

| Measured | Result | Limit |
|---|---|---|
| Recall of one scope, median p95 | 149.6 ms | 200 ms |
| Recall of one scope, p99 over all runs | 154 ms | 1,200 ms |
| Batch of seven scopes, median p95 | 181.6 ms | 350 ms |
| Batch of seven scopes, p99 over all runs | 190 ms | 1,200 ms |
| Capture, median p95 | 9.2 ms | 20 ms |
| Failed recalls and batches | 0 of 12,500 | 0 |
| Results from outside the scopes | 0 | 0 |
| Changed text results on 2,000 frozen queries | 0 | 0 |

Peak memory was 267 to 274 MiB. The phase 3 workload, run again without a
provider, had a recall p95 of 5.9 ms and p99 of 6.9 ms (phase 3: 5.9 and 6.7).

## Quality on the frozen queries
Hybrid minus text recall@10 has a paired 95% confidence interval whose lower end
is +0.225 (limit -0.01). Mean recall@10:

| Kind of query | Queries | Text | Hybrid | Hybrid, meaningless vectors |
|---|---|---|---|---|
| reference (an exact ID) | 500 | 1.000 | 1.000 | 1.000 |
| same word | 1,000 | 0.750 | 0.922 | 0.693 |
| other word | 500 | 0.193 | 0.809 | 0.226 |
| all | 2,000 | 0.673 | 0.913 | 0.653 |

The queries and vectors are synthetic and were designed with this feature. They
show that merging works, not how good any real model is. A bad model makes results
worse than text search alone: with meaningless vectors, same-word queries lost
0.057.

## Cost to captures
Medians of five short paired runs against phase 3 (44e0656), taken straight after
the benchmarks. The phase 3 server never has a provider.

| Clients, duplicates | Throughput | p95 | Peak memory, MiB | With provider: throughput | p95 | Peak memory, MiB |
|---|---|---|---|---|---|---|
| 16, fixed 5 per second | 0% | 0% | 72 to 73 | 0% | -5% (6.7 to 6.3 ms) | 72 to 74 |
| 1, none | +6% | -17% | 97 to 94 | +1% | 0% | 94 to 102 |
| 1, 50% | +5% | -8% | 92 to 95 | +1% | -7% | 91 to 101 |
| 8, none | +17% | -9% | 100 to 101 | +11% | -3% | 100 to 162 |
| 8, 50% | +16% | -8% | 110 to 100 | +10% | +11% (17.2 to 19.1 ms) | 99 to 130 |
| 32, none | +16% | -13% | 309 to 185 | +12% | -10% | 306 to 188 |
| 32, 50% | +15% | -11% | 267 to 137 | +11% | -14% | 261 to 155 |

With a provider, 8 clients and 50% duplicates, p95 rose by 11% and peak memory by
31%. With 8 clients and no duplicates, peak memory rose by 62%. The plan allows
10%. An earlier measurement of the same server code did not show these three.
It showed p95 at 5 captures per second with a provider 17% higher (6.3 to 7.4
ms), which this one does not. So a provider may cost something, but these short
runs vary too much to say how much. Peak memory varies strongly between them.

## Machine
Measured on 2026-12-25 on the reserved development machine under decisions 0004
and 0006, not on a dedicated one: 4 ARM64 CPUs, 15 GiB of usable memory, network
block storage. The manifest says `isolated` in that sense only. PostgreSQL, Docker
and the update timers were stopped.

Load was logged every 10 seconds. While this step was measured, processes
identified as outside the test averaged at most 0.6% of the CPU over any minute
(limit 10%). CPU time that matched no process is not in that figure. Available
memory stayed above 11.9 GiB. The same server code was
measured once before, with recall p95 149.7 ms, batch 181.2 ms and capture 8.7 ms.

## Review
A separate Claude agent, which did not write the code, reviewed the whole phase
with the code-review skill. A second one reviewed the fixes three times. They
reported 18, 8, 5 and 3 problems. The most serious was in an earlier fix: startup
could drop confirmed writes from a damaged log without a message. All were fixed,
or are documented as limits in decision 0008. In the last round nothing blocked a
merge. The last commit fixes that round's three small findings and was not
reviewed again.

Later, tests that left a server running at their end crashed on GitHub's x86
machines, and one timing test failed there. Commit 83c70d6 corrects those tests and
no server code. It was not reviewed either. The results recorded before it were
removed, and everything was measured again.

No second person reviewed this change (decision 0006). This record was written
by an AI assistant (Claude).

Not tested: a real embedding provider, real power loss, a really full disk, and
the merge gate on GitHub.

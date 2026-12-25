# V07 review

Decision: PASS

Commit tested: 57abc61

All cases pass. An independent oracle that stores no intervals agreed with the
store after each of 10,000 changes, on 175,240 answers. Each of five runs held
100,000 claims in 100 scopes with up to 100 versions, and took 20 questions and 5
corrections per second from 16 clients.

| Measured | Result | Limit |
|---|---|---|
| Correction, median p95 | 6.2 ms | 20 ms |
| Question about an earlier time, median p95 | 2.7 ms | 100 ms |
| Failed requests | 0 | 0 |
| Answers from outside the scope | 0 | 0 |
| Differences from the oracle | 0 of 10,000 changes | 0 |

Peak memory was 108 to 111 MiB. In every run, p99 was at most 8.4 ms for
corrections and 5.4 ms for questions.

## Recall and capture
The workloads of V09a and V09b, run again. The merge gate does not check these.

| Measured | Phase 4 | Now | Limit |
|---|---|---|---|
| Text recall, median p95 | 5.9 ms | 6.0 ms | 100 ms |
| Text recall, p99 | 6.9 ms | 7.5 ms | 1,200 ms |
| Hybrid recall, median p95 | 149.6 ms | 149.6 ms | 200 ms |
| Batch of seven scopes, median p95 | 181.6 ms | 181.8 ms | 350 ms |
| Hybrid recall and batch, p99 | 190 ms | 190 ms | 1,200 ms |
| Capture during hybrid recall, median p95 | 9.2 ms | 9.1 ms | 20 ms |
| Failed recalls and results from outside the scopes | 0 | 0 | 0 |
| Changed text results on 2,000 frozen queries | 0 | 0 | 0 |

The p99 of text recall rose by 9%, which is within the plan's 10%.

## Cost to captures
Medians of five short paired runs against phase 4 (da0d121). Both servers have the
provider where there is one.

| Clients, duplicates | Throughput | p95 | Peak memory, MiB | With provider: throughput | p95 | Peak memory, MiB |
|---|---|---|---|---|---|---|
| 16, fixed 5 per second | 0% | -10% | 73 to 74 | 0% | +3% | 75 to 78 |
| 1, none | +1% | -2% | 95 to 95 | -1% | +1% | 104 to 104 |
| 1, 50% | -1% | +1% | 94 to 94 | -2% | +2% | 100 to 101 |
| 8, none | 0% | 0% | 164 to 105 | 0% | +1% | 171 to 160 |
| 8, 50% | 0% | +1% | 113 to 115 | -1% | +1% | 106 to 143 |
| 32, none | -1% | +1% | 179 to 179 | 0% | -1% | 186 to 185 |
| 32, 50% | +2% | -3% | 136 to 125 | +1% | 0% | 156 to 156 |

With a provider, 8 clients and 50% duplicates, peak memory rose by 35%. The plan
allows 10%. It was higher in four of the five pairs. An earlier measurement, before
the last fixes, showed 13% there and 16% without a provider. With 8 clients, single
runs of the same server differ a lot, but a real increase in this case is possible.
Its cause was not looked for.

The container image grew by 12% since phase 3, from 19.0 to 21.3 MB.

## Machine
Measured on 2026-12-25 on the reserved development machine under decisions 0004
and 0006, not on a dedicated one: 4 ARM64 CPUs, 15 GiB of usable memory, network
block storage. The manifest says `isolated` in that sense only. PostgreSQL, Docker
and the update timers were stopped.

Load was logged every 10 seconds. Processes identified as outside the test averaged
at most 1.4% of the CPU over any minute (limit 10%). CPU time that matched no
process is not in that figure. Available memory stayed above 10.3 GiB, and there was
almost no swapping.

An earlier full measurement of commit e73c197 also met every limit. It does not
count, since review led to changes.

## Review
Separate Claude agents, which did not write the code, reviewed this phase in seven
rounds. The first two found problems that blocked a merge, such as unverified
statements that could freeze a verified value, and large numbers stored as
different ones. A later one found that a startup repair could hide the loss of a
confirmed write in a rare case. The sixth killed the process at more than 1,100
points of a startup with a repair, and the store always reopened with the right
data. The seventh found two gaps in fixes for damaged stores.

CodeRabbit reviewed the pull request twice. Eight of its first nine findings were
fixed. The ninth asks the gate to check recall and capture for this step, which are
reported above instead.

Problems found were fixed or are documented as limits, mostly in decisions 0008 and
0009. No agent reviewed the last commit, 57abc61, which fixes the seventh round.
CodeRabbit did. It noted that a scope's freshness record deleted by hand is not
restored, which is accepted.

No second person reviewed this change (decision 0006). This record was written by an
AI assistant (Claude).

Not tested: real power loss, a real embedding provider, an event replaced in the
middle of a search, and a fact in an unreadable block of a database file.

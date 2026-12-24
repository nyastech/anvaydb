# V05a review

Decision: PASS

Commit tested: f55984f95e691a233d7f3df0e50b291c665e9b88

All cases pass. In five runs per size, an index that followed the changes and a
fresh rebuild held the same IDs, revisions and content: no mismatch.

| Events | Slowest rebuild, s | Index bytes per event | Query p50, ms | p95, ms | p99, ms |
|---|---|---|---|---|---|
| 10,000, first searches | 1.8 | 191 | 0.45 | 1.03 | 1.26 |
| 10,000, warm | 1.8 | 191 | 0.45 | 1.03 | 1.27 |
| 100,000, first searches | 18.2 | 165 | 2.22 | 5.27 | 7.16 |
| 100,000, warm | 18.2 | 165 | 2.21 | 5.25 | 7.10 |

All figures are the worst run's. The limits at 100,000 events are 120 s for a
rebuild and 100 ms for the query p95.

The cold start is measured as the first searches after opening the index. The files were
still in the system's cache, so these are not cold-disk figures.

## Machine
Measured on 2026-12-24 on the reserved development machine under decisions 0004
and 0006, not on a dedicated one: 4 ARM64 CPUs, 15 GiB of usable memory, network
block storage. The manifest says `isolated` in that sense only.

Load was logged every 10 seconds. While this step was measured, processes
identified as outside the test averaged at most 0.7% of the CPU over any minute
(limit 10%). CPU time that matched no process is not in that figure. It was high
only while the benchmarks were compiled, when nothing was measured. Available
memory stayed above 12.5 GiB. This run was made once.

## Review
A separate Claude agent, which did not write the code, reviewed the whole phase
with the code-review skill, then the fixes twice. It found no loss of
acknowledged events and no leak between tenants or scopes. It did find that a
damaged change log or damaged event list could stop indexing for every tenant,
that lost index files were not noticed while running, and faults in the Python
client. These were fixed, most with regression tests. The last small commit, which
fixes its final findings, was not reviewed again.

Accepted, not fixed: a truncated index file may go unnoticed until a restart; a
panic caused by one event's text would repeat; and a rebuild needs room for the
old and the new index. No test covers the handling of such a panic.

No second person reviewed this change (decision 0006). This record was written
by an AI assistant (Claude).

Not tested: real power loss, a really full disk, and the merge gate on GitHub.

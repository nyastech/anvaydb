# V03b review

Decision: PASS

Commit tested: f55984f95e691a233d7f3df0e50b291c665e9b88

All cases pass. Five runs captured 1,000 events each, at 5 per second from 16
clients, and searched for every one.

- The worst run's p95 from capture to a recall that returns the event was
  0.49 s (limit 5).
- All 5,000 events were found, each exactly once.
- With indexing running, the median capture p95 was 6.1 ms (limit 20).

V03b-04 builds the state on disk that a crash leaves behind. It does not kill the
process at that exact moment. Other tests kill it at random moments.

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

# V09a review

Decision: PASS

Commit tested: f55984f95e691a233d7f3df0e50b291c665e9b88

All cases pass. Each of five runs held 100,000 events in 100 workspaces and took
20 recalls and 5 captures per second from 16 clients.

- Median recall p95 was 5.9 ms (limit 100), and p99 over all runs was 6.7 ms
  (limit 1,200).
- Median capture p95 was 9.2 ms (limit 20).
- None of 10,000 recalls failed or returned an event from outside its scope.
- Peak memory was 173 to 176 MiB.
- Five clean container starts from an empty volume succeeded. The slowest was
  ready in 419 ms. Idle memory was 18 MiB and the image is 19.0 MB.

## Cost to captures
Medians of five short paired runs against phase 2 (581ae8e), taken straight after
the benchmarks. Keeping the text index up to date causes these costs:

| Clients, duplicates | Throughput | p95 | Peak memory, MiB |
|---|---|---|---|
| 16, fixed 5 per second | 0% | +6% | 38 to 74 |
| 1, none | -11% | +28% (4.0 to 5.1 ms) | 57 to 101 |
| 1, 50% | -7% | +14% | 58 to 96 |
| 8, none | -14% | +24% | 70 to 321 |
| 8, 50% | -15% | +33% (13.5 to 18.0 ms) | 71 to 260 |
| 32, none | -15% | +19% | 79 to 289 |
| 32, 50% | -14% | +18% (70 to 82 ms) | 78 to 262 |

Every row exceeds the 10% that the plan allows for a regression in at least one
figure; the first row only in memory. This phase sets no limit for them.

The memory is the process's own, not mapped files. In two separate checks of
75 seconds at full speed with 8 clients, about 16,000 captures each, the peak was
113 and 129 MiB and memory levelled off, so there was no sign of a leak. Why the
short benchmark peaks near 300 MiB is not known. With two allocator pools instead
of the default, the peak in those checks was 97 and 109 MiB.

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

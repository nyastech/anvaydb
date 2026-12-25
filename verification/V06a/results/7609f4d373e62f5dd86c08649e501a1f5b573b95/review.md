# V06a review

Decision: PASS

Commit tested: 83c70d6cc8ea9fbf3543f86421541ff20b785930
Measured on: a4a41ddef2a074c6d27ae00c0a980e43fa10ef18, which has exactly the same files. The
commits were moved onto main after the measurement.

All cases pass. Each of five runs held 100,000 events with vectors of 1,536
dimensions in 100 workspaces of uneven size, and made 700 queries per group.

- Every search returned the IDs and order of the independent search: 0 mismatches
  in 10,500 queries.
- In the largest workspace the median query p95 was 41.9 ms (limit 100).
- Peak memory was 217 to 228 MiB (limit 1,024).
- Storing all vectors took 15.2 to 15.4 s, and an event took 5.3 KB on disk.

| Workspaces | Vectors | p50, ms | p95, ms | p99, ms |
|---|---|---|---|---|
| largest | 15,012 | 40.7 | 41.9 | 43.8 |
| median | 420 | 1.3 | 1.5 | 1.5 |
| smallest | 206 | 0.7 | 0.7 | 0.8 |

The figures are medians of the five runs. They exclude the provider's time. In the
fourth run the p95 of the largest workspace was 57.0 ms; in the others it was 41 to
43 ms.

Search time grows with the number of vectors in a scope, because every one is
compared. At this rate a scope of about 35,000 vectors would reach 100 ms. That is
an estimate and was not measured. An approximate index is planned as V06b.

The acceptance text got one clarifying sentence after its first commit, and before
this run: the independent search uses 64-bit numbers, so similarities within
0.000001 count as equal.

## Machine
Measured on 2026-12-25 on the reserved development machine under decisions 0004
and 0006, not on a dedicated one: 4 ARM64 CPUs, 15 GiB of usable memory, network
block storage. The manifest says `isolated` in that sense only. PostgreSQL, Docker
and the update timers were stopped.

Load was logged every 10 seconds. While this step was measured, processes
identified as outside the test averaged at most 0.7% of the CPU over any minute
(limit 10%). CPU time that matched no process is not in that figure. Available
memory stayed above 12.6 GiB. The same server code was
measured once before, at 42.8 ms.

The hypervisor took 10% of the CPU for one 10-second span during this step; its
average was 0.3%.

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

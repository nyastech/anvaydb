# V04 review

Decision: PASS

Commit tested: aa15c0baa1ee9809acbe4f7b0fca21024cb7d74a

All sixteen cases pass. In each of five runs, a 10,000-job backlog drained while
new events arrived at 5 per second, about 20% of first attempts failed and one
worker was lost with 8 jobs in hand. Every event ended with one correct result
after at most 3 attempts.

| Run | Drain, s | Jobs/s | Attempts | Oldest job, s | Capture p95, ms | Lag p95, ms |
|---|---|---|---|---|---|---|
| 1 | 30.9 | 323 | 13,877 | 62.1 | 6.23 | 2,001 |
| 2 | 32.3 | 309 | 13,999 | 63.4 | 6.17 | 2,001 |
| 3 | 32.9 | 304 | 13,932 | 63.8 | 5.38 | 3,400 |
| 4 | 33.1 | 302 | 13,981 | 64.3 | 5.55 | 3,399 |
| 5 | 30.9 | 323 | 14,000 | 62.0 | 5.37 | 2,001 |

The slowest run drained 302 jobs per second (limit 100). The median capture p95
was 5.55 ms (limit 20), and the worst lag p95 was 3.40 s (limit 5). The oldest job's
age includes the time taken to fill the backlog.

V04-10 injects a failure on each side of a commit. It does not kill a process.

## Cost to captures
Not limited in this phase. Medians of five short paired runs against phase 1
(7ad3c3e), taken straight after the benchmark:

- Throughput at full speed was 1.2 to 3.8% lower.
- p95 changed by -7.9 to +4.1%, except +13.0% (62 to 70 ms) for 32 clients with
  half the requests duplicates.
- Peak memory rose by 11 to 80% in five of seven cases, most with one client:
  about 34 to 61 MiB. The highest in any case stayed near 79 MiB.

The last p95 figure and those five memory figures exceed the 10% the plan allows
for a regression.

## Machine
Measured on 2026-12-24 on the reserved development machine under decisions 0004
and 0006, not on a dedicated one: 4 ARM64 CPUs, 15 GiB of usable memory, network
block storage. The manifest says `isolated` in that sense only.

Load was logged every 10 seconds. During the benchmark, processes identified as
outside the test averaged at most 1.0% of the CPU over any minute (limit 10%).
CPU time that could not be matched to a process is not in that figure. Including
it gives at most 1.4% over any minute once compilation had ended. It was higher
in the first 40 seconds, while the benchmark was compiled and nothing was measured.
Available memory stayed above 14.1 GiB and swapping below 62 KiB/s in every
minute. No rejection rule was met. This run was made once.

## Review
A separate Claude agent, which did not write the code, reviewed the whole change
with the code-review skill and then each round of fixes. It found no loss or
duplication of acknowledged events and no leak between tenants. Its valid
findings were fixed, those in the code with regression tests. None was rejected.
It read the source and ran nothing.

No second person reviewed this change (decision 0006). This record was written
by an AI assistant (Claude).

Not tested: real power loss, and the changed merge gate on GitHub, which runs
from `main` only after this change is merged.

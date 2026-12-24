# V03a review

Decision: PASS

Commit tested: f245b1dcd1c31a8f5f012227b858ea590beb59bd

All twelve cases pass. At the reference load, p95 was 5.98, 5.71, 5.89, 5.50 and
5.21 ms: median 5.71 ms (limit 20). All 35 measurements reopened the store after
SIGKILL and found exactly the acknowledged events, with none lost or duplicated.

Reported, not limited: about 317 events per second at saturation, with p95 near
27 ms for 8 clients and 108 ms for 32. Peak memory was at most 84 MiB. Writes are
synced one at a time, so more clients add waiting rather than throughput.

## Machine
Measured on 2026-12-24 on the reserved development machine under decision 0004,
not on a dedicated one: 4 ARM64 CPUs, 15 GiB of usable memory, network block
storage. The manifest says `isolated` in that sense only.

Load was logged every 10 seconds. During the benchmark, processes identified as
outside the test averaged at most 1.1% of the CPU over any minute (limit 10%).
CPU time that could not be matched to a process is not in that figure; adding it
gives at most 2.7% over any minute once measuring began, and 11.3% in the first
minute, while the benchmark itself was being compiled and nothing was measured.
Available memory stayed above 13.8 GiB and swapping below 2 KiB/s in every minute.
No rejection rule was met.

An earlier full run on commit ceda310 also passed. It was not used, because
review fixes changed the code afterwards. This run was made once.

## Review
Automated reviews with the Codex CLI covered the code; valid findings were fixed
with regression tests, and rejected ones are in decision 0002. This record was
written by an AI assistant (Claude). It is not the independent human approval,
which must be given on the pull request before merge.

Not tested: real power loss.

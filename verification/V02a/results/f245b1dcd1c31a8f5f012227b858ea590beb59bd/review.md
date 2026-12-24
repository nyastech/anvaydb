# V02a review

Decision: PASS

Commit tested: f245b1dcd1c31a8f5f012227b858ea590beb59bd

All ten cases pass. 10,000 of 10,000 decisions match the reference policy, and
the p95 check cost is 0.039 ms (limit 1 ms), measured on a real disk.

This step changes access policy, so acceptance also requires independent human
approval. That was still outstanding when this record was written.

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

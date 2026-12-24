# V06a acceptance

- All cases pass.
- With 100,000 events over 100 unevenly sized workspaces and 1,536 dimensions,
  every search returns exactly the IDs and order of an independent search. That
  one uses 64-bit numbers, so similarities within 0.000001 count as equal.
- In the group of the largest workspaces, the median of run-level query p95 is
  at most 100 ms, without the provider's time.
- Peak memory of the server stays at most 1,024 MiB.
- Report for each group of workspace sizes: p50, p95 and p99; also the time to
  store all vectors and the disk space per event.
- Measured on an isolated runner, or on the reserved development machine under
  decisions 0004 and 0006. Otherwise this step is BLOCKED.

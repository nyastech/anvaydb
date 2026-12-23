# V03a acceptance

- All cases pass, with zero lost acknowledged events and zero duplicates.
- First baseline, isolated runner: median of run-level capture p95 at most
  20 ms at the reference load of 5 writes per second with 16 clients.
- Report p50, p95, p99, logical events and attempts per second, WAL bytes and
  peak memory for every sweep variant. Saturation figures are reported, not
  gated, on the first run.
- Later runs: at most 10% higher p95, 5% lower throughput and 10% higher peak
  memory, using five paired, alternating runs.
- Runs on a shared machine are development data and leave this step BLOCKED.

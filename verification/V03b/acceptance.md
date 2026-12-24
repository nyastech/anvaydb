# V03b acceptance

- All cases pass.
- At 5 writes per second with 16 clients, the worst run's p95 from capture to
  a recall that returns the event is at most 5 s, the source plan's lag budget.
- Every acknowledged event is found, exactly once.
- With indexing running, the median of run-level capture p95 stays at most 20 ms.
- Measured on an isolated runner, or on the reserved development machine if the
  owner extends decision 0004 to this phase. Otherwise this step is BLOCKED.

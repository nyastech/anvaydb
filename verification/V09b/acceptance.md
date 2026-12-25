# V09b acceptance

- All cases pass.
- The provider takes 100 ms per call. The source plan's budgets exclude that
  time, so it is added to them here: the median of run-level p95 is at most 200 ms
  for one scope and 350 ms for seven. p99 over all runs is at most 1.2 s for both.
- No recall fails, none returns an event from outside its scopes, and the median
  capture p95 stays at most 20 ms.
- On 2,000 frozen queries, text search returns the frozen results. The lower end
  of the paired 95% confidence interval of hybrid minus text recall@10 is at
  least -0.01. Report it for each kind of query too, and for vectors without any
  meaning, which have no limit.
- Report capture throughput, p95 and peak memory against phase 3, with and
  without a provider, naming any change beyond the plan's regression limits.
- Measured as V06a requires.

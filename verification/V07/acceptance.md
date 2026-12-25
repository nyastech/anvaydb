# V07 acceptance

- All cases pass.
- After 10,000 seeded changes, every answer equals that of an independent
  in-memory oracle, which stores no intervals and shares no code with the server.
  The changes include corrections, withdrawals, late values, refused ones, clocks
  set back and claims with many values. Questions cover both sides of every edge
  that a change creates.
- With 100,000 claims in 100 scopes and up to 100 versions per claim, the medians
  of run-level p95 are at most 20 ms for a correction (the source plan's budget
  for a durable write) and 100 ms for an as-of question (its budget for a lookup
  in a recall).
- No request fails, and no answer comes from outside its scope.
- Recall and capture stay within the limits of V09a and V09b. Report throughput,
  p95 and peak memory against phase 4, naming any change beyond the plan's
  regression limits. The review record states these results. The merge gate does
  not check them.
- Measured on an isolated runner, or on the reserved development machine under
  decisions 0004 and 0006. Otherwise this step is BLOCKED.

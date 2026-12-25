# V09a acceptance

- All cases pass.
- With 100,000 events over 100 workspaces, at 20 recalls and 5 captures per
  second from 16 clients: the median of run-level recall p95 is at most 100 ms,
  p99 over all runs is at most 1.2 s, and the median capture p95 is at most 20 ms.
- No recall fails, and none returns an event from outside its scope.
- Five clean container starts from an empty volume all succeed. Report image
  size, time until ready and idle memory.
- Report peak memory and capture figures against phase 2, with any change
  beyond the plan's regression limits named in the review and pull request.
- Measured as V03b requires.

# V05a acceptance

- All cases pass.
- At 10,000 and 100,000 events over 100 unevenly sized workspaces, an index that
  followed the changes and a fresh rebuild hold the same IDs, revisions and
  content in every run.
- First baseline: the slowest rebuild of 100,000 events takes at most 120 s, and
  the worst run's query p95 at that size is at most 100 ms.
- Report for each profile: rebuild time, index bytes per event, and p50, p95 and
  p99 query time, separately for a cold start and a warm index.
- Measured as V03b requires.

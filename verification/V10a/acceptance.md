# V10a acceptance

- All cases pass.
- After 5,000 seeded captures, fact changes and erasures, every lookup and answer
  equals that of an independent in-memory model that shares no code with the
  server.
- With 100,000 events and 20,000 facts in 100 scopes, while 5 events per second are
  captured and 20 recalls per second run:
  - The median of run-level p95 until an erasure is acknowledged is at most 20 ms
    for one event (the source plan's budget for a durable write) and 100 ms for 100.
    The slowest of all for 10,000 takes at most 1 second.
  - No request sent after an acknowledgement returns anything erased.
  - Every erasure completes. The slowest for 10,000 events takes at most 2 minutes.
  - Capture p95 stays within 20 ms and recall p95 within 100 ms, measured over the
    whole run, including the time in which files are rewritten.
  - No request fails.
- The source plan sets no time for an erasure. These limits were chosen before the
  code was written.
- Report throughput, p95 and peak memory of capture and recall against phase 5,
  naming any change beyond the plan's regression limits. The merge gate does not
  check them.
- Measured on an isolated runner, or on the reserved development machine under
  decisions 0004 and 0006. Otherwise this step is BLOCKED.

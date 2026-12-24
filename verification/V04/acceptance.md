# V04 acceptance

- All cases pass.
- In each of five runs, a 10,000-job backlog with injected failures and a lost
  worker drains to empty while new events keep arriving at 5 per second.
  Every event ends with one correct result and at most 8 attempts.
- First baseline: the slowest run drains at least 100 jobs per second, 20 times
  the arrival rate. The rate covers the whole drain, including retry delays.
- With workers running at the reference arrival rate, the median of run-level
  capture p95 stays at most 20 ms, and p95 from capture to processed at most
  5 s, the source plan's index lag budget.
- Report the oldest job age, attempts per event and drain time of every run.
- Measured on an isolated runner. Otherwise this step is BLOCKED.
- This step adds an access action. No second person can approve it, so a separate
  agent reviews it (decision 0006).

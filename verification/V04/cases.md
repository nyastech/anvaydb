# V04: jobs, retries and recovery

"Changes nothing" means that the job, its result and the queue are identical
before and after, including after the store is reopened.

| Case | Action | Required outcome |
|---|---|---|
| V04-01 | Capture an event with the server running, then restart it | Status goes from `captured` to `processed` and stays so; one result, which matches the event |
| V04-02 | A worker disappears without releasing its job | Nobody gets the job before the lease expires; afterwards another worker does, and there is one result |
| V04-03 | Complete a job after its lease expired, before anyone reclaims it | Rejected; changes nothing |
| V04-04 | Complete a job with an old generation after it was reclaimed | Rejected; changes nothing; the new lease still completes |
| V04-05 | Complete a job as another worker, twice, or after it finished or failed | Only the first valid completion counts; the others change nothing |
| V04-06 | During a lease the event is removed, its revision changes, or the pipeline version changes | Rejected; changes nothing; a removed event's job is cancelled when next claimed |
| V04-07 | The processor fails every time | Exactly the allowed attempts, with growing, jittered and capped delays; then `failed` in the status and the failed list, with a stable error code only |
| V04-08 | Replay a failed job, also from 32 clients at once; replay a job that has not failed | One replay succeeds and the event is processed; every other attempt is 409 and changes nothing |
| V04-09 | Read status, list failed jobs or replay without the exact grant, or from another tenant | Refused like an unknown event or scope, with no details; changes nothing |
| V04-10 | Kill before and after the commit of a claim, a completion, a retry and a replay, then reopen | The whole change or none of it; the event still ends with one result |
| V04-11 | 32 workers claim from one queue at the same time | No job is leased twice; every job is leased |
| V04-12 | One tenant has a large backlog and another has one job | The small tenant's job is in the next claim |
| V04-13 | Stop the server while a job is running | It exits in time; the job is released at once and keeps its attempts |
| V04-14 | Drain 10,000 jobs with failures, panics and lost workers injected | The queue empties; every event has one result; no job exceeds its attempts |
| V04-15 | A processor panics or never returns | It uses up one attempt; other jobs keep going |
| V04-16 | Read the metrics | Queue sizes, oldest age, attempts, retries and failures are right; no tenant, scope, actor, event or content; not served on the public address |

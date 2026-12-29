# V13b review

Decision: PASS

Commit tested: 8f24e18

All cases pass. No limit was changed after a measurement. **The service that is left was a stand-in in the same process. This
says nothing about CortexDB itself, live traffic or real data.**

| Measured | Result | Limit |
|---|---|---|
| Tenants that moved and went back at the same time | 2 | 2 |
| Events that the application kept | 2,048 | at least 1,500 |
| Events that it erased | 92 | at least 40 |
| Faults: 252 failed requests, 184 lost answers, 50 dead workers, 3 killed servers | 489 | at least 100 |
| Kept events that one of the services lacks in the end | 0 | 0 |
| Stored twice, left after an erasure, or with content left in the outbox | 0 | 0 |
| Comparisons, with 1,000 hits | 100 | 100, with at least 500 hits |
| Hits that the tenant may not see, or that nobody can explain | 0 | 0 |
| Other checks that failed, such as a switch that came too early and was not refused | 0 | 0 |

What the services have was read without asking the outbox. For AnvayDB, it comes from an export of the stopped server.

**Random orders:** a test runs 400 orders of stores, erasures, repairs, crashes, late workers and disabled services, which also
happen in the middle of each other. Before this record, 40,000 others were run with the same tools. All ended right.

**To see whether the tests notice mistakes,** 56 were built in, one at a time. All were noticed, some only after a test was added.

**It was measured twice.** The first run passed too, but its results were not kept, since the data of the test was in memory.

## Not tested
- CortexDB or any other real service, live traffic, and customer data.
- A database other than SQLite. The guide says so.
- A worker that takes longer than its lease and then dies. It can leave a copy of an erased event in the old service. AnvayDB
  itself refuses such an event.
- Real networks. The server ran on the same machine.

## Review
Two separate Claude agents, which did not write this, reviewed the first and the last version. Codex reviewed eleven versions in
between. A twelfth pass ended early, since its credit was used up. No second person reviewed it (decision 0006). This record
was written by an AI assistant (Claude).

- **Claude, first version:** 25 findings, all fixed. The most important: an erased event could come back through history that was
  added at the same moment.
- **Codex:** 37 findings. 36 are fixed. One was not right: it said that a read stays open during an erasure, but all is read
  before the first request.
- **Claude, last version:** 7 findings, all fixed, and code that was not needed was removed. The most important: an erasure could
  miss history whose ID was not known. The fixes for these had no further review.

## Machine
Measured on 2026-12-29 on the reserved development machine (decisions 0004 and 0006). PostgreSQL, Docker and the update timers
were paused.

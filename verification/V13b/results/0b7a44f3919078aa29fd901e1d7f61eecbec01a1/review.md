# V13b review

Decision: PASS

Commit tested: 0b7a44f

All cases pass. No limit was changed after a measurement. **The service that is left was a stand-in in the same process. This
says nothing about CortexDB itself, live traffic or real data.**

| Measured | Result | Limit |
|---|---|---|
| Tenants that moved and went back at the same time | 2 | 2 |
| Events that the application kept | 2,037 | at least 1,500 |
| Events that it erased | 103 | at least 40 |
| Faults: 250 failed requests, 185 lost answers, 52 dead workers, 3 killed servers | 490 | at least 100 |
| Kept events that one of the services lacks in the end | 0 | 0 |
| Stored twice, left after an erasure, or with content left in the outbox | 0 | 0 |
| Comparisons, with 1,000 hits | 100 | 100, with at least 500 hits |
| Hits that the tenant may not see, or that nobody can explain | 0 | 0 |
| Other checks that failed, such as a switch that came too early and was not refused | 0 | 0 |

What the services have was read without asking the outbox. For AnvayDB, it comes from an export of the stopped server.

**Random orders:** a test runs 400 orders of stores, erasures, repairs, crashes, late workers and disabled services, which also
happen in the middle of each other. Before this record, 40,000 others were run with the same tools. All ended right.

**To see whether the tests notice mistakes,** 86 were built in, one at a time. All were noticed, some only after a test was added.

**This is the third measurement.** All passed. The results of the first were not kept, since the data of the test was in memory.
After the second, reviews changed the tools, and GitHub refused the change: its older Python printed a warning that the test took
for a skipped test. Since then, the application also stores and erases during each stage of the move.

## Not tested
- CortexDB or any other real service, live traffic, and customer data.
- A database other than SQLite. The guide says so.
- A worker that takes longer than its lease and then dies. It can leave a copy of an erased event in the old service. AnvayDB
  itself refuses such an event.
- Real networks. The server ran on the same machine.

## Review
Two separate Claude agents, which did not write this, reviewed an early and a later version. Codex finished 24 passes over the
versions before, between and after. No second person reviewed it (decision 0006). This record was written by an AI assistant
(Claude).

- **Claude, first version:** 25 findings, all fixed. The most important: an erased event could come back through history that was
  added at the same moment.
- **Claude, later version:** 7 findings, all fixed. The most important: an erasure could miss history whose ID was not known.
- **Codex:** 66 findings. 64 are fixed. The most important of the last passes: an ID that arrived late was lost, and a wrong
  hit was not noted while the database was locked. Two were not right: one said that a read stays open during an erasure, but
  all is read before the first request. The other said that a report without one kind of fault is accepted, but it is refused.
- **CodeRabbit:** 5 findings about these tools, 4 fixed. The most important: an erasure in AnvayDB counted as done although
  the event could be hidden from the token. **Not followed:** the check of this evidence should be on `main` before the step is.
  It can only get there with this change. It was run on this record by hand, and runs on `main` after the merge.
- **The last Codex pass** found two settings that cannot work and were accepted. The fix for that had no further review.

## Machine
Measured on 2026-12-29 on the reserved development machine (decisions 0004 and 0006). PostgreSQL, Docker and the update timers
were paused.

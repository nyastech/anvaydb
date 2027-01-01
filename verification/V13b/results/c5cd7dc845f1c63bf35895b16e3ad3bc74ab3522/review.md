# V13b review

Decision: PASS

Commit tested: c5cd7dc

All cases pass. No limit was changed after a measurement. **The service that is left was a stand-in in the same process. This
says nothing about CortexDB itself, live traffic or real data.**

**This is from the second full run.** In the first one, a test of V12d failed (see there). All numbers of this step were within their limits then
too. The version is now 0.1.0-alpha.4, and no code of the server changed since the record before.

| Measured | Result | Limit |
|---|---|---|
| Tenants that moved and went back at the same time | 2 | 2 |
| Events that the application kept | 2,037 | at least 1,500 |
| Events that it erased | 103 | at least 40 |
| Faults: 291 failed requests, 188 lost answers, 47 dead workers, 3 killed servers | 529 | at least 100 |
| Kept events that one of the services lacks in the end | 0 | 0 |
| Stored twice, left after an erasure, or with content left in the outbox | 0 | 0 |
| Comparisons, with 1,000 hits | 100 | 100, with at least 500 hits |
| Hits that the tenant may not see, or that nobody can explain | 0 | 0 |
| Other checks that failed, such as a switch that came too early and was not refused | 0 | 0 |

What the services have was read without asking the outbox. For AnvayDB, it comes from an export of the stopped server.

**Random orders:** a test runs 400 orders of stores, erasures, repairs, crashes, late workers and disabled services, which also
happen in the middle of each other. Before an earlier record, 40,000 others were run with the same tools. All ended right.

**To see whether the tests notice mistakes,** 93 were built in for the records before, one at a time. All were noticed, some only after a test was added.

**The tools are the same as in the record before.** Since #23, the server changed in how it starts and makes
backups (V12d). Since #20 they go by the order in which things were
stored, and not by the clock. The age of a check still comes from the clock, and a check from the future does not count.

**This is the sixteenth measurement. The fourth failed.** An event was on its way when the check before the switch began, so the
switch was refused, as intended. The test only tried the switch again, which cannot help, and so did the guide. Both now check
once more. That run ended there, before it counted what both services have. To test the change, new events were stored right
before the check in two more runs. It was needed each time, and both passed. The fifth passed. It was repeated since `main`
had changed, and two more faults were fixed with that.

The first three passed. The results of the first were not kept, since the data of the test was in memory. After the second,
reviews changed the tools, and GitHub refused the change: its older Python printed a warning that the test took for a skipped
test. Since the third, the test also stores and erases during each stage of the move. After that one, a review found one more
fault.

## Not tested
- CortexDB or any other real service, live traffic, and customer data.
- A database other than SQLite. The guide says so.
- A worker that takes longer than its lease and then dies. It can leave a copy of an erased event in the old service. AnvayDB
  itself refuses such an event.
- Real networks. The server ran on the same machine.

## Review
Three separate Claude agents, which did not write this, reviewed an early version, a later one and the last change of these
tools. Codex finished 26 passes over the versions before, between and after, and more over the last change. No second person reviewed it (decision 0006). This record was written by an AI assistant
(Claude).

- **Claude, first version:** 25 findings, all fixed. The most important: an erased event could come back through history that was
  added at the same moment.
- **Claude, later version:** 7 findings, all fixed. The most important: an erasure could miss history whose ID was not known.
- **Codex:** 68 findings. 66 are fixed. The most important of the last passes: an ID that arrived late was lost, and a wrong
  hit was not noted while the database was locked. Two were not right: one said that a read stays open during an erasure, but
  all is read before the first request. The other said that a report without one kind of fault is accepted, but it is refused.
- **CodeRabbit:** 11 findings about these tools and the check of this record, 10 fixed. The most important: an erasure in AnvayDB counted as done although
  the event could be hidden from the token. **Not followed:** the check of this evidence should be on `main` before the step is.
  It can only get there with this change. It was run on this record by hand, and runs on `main` after the merge.
- **The last Codex pass** found that an erased event was sent once more to learn an ID that was already known. The fix for that
  had no further review.
- **The last change:** the Claude agent ran 1,500 random orders with the tools before and after it, and found no difference in
  what is allowed. Codex had two findings. It noticed that a malformed report ended the check of evidence with an error, which
  is fixed and had no further review. **Not followed:** outboxes with the tables from before should be converted. Those were
  never in a release.

## Machine
Measured on 2027-01-01 on the reserved development machine (decisions 0004 and 0006). PostgreSQL, Docker and the update timers
were paused.

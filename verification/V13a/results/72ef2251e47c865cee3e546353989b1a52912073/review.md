# V13a review

Decision: PASS

Commit tested: 72ef225

All cases pass. No limit was changed after a measurement. **This says nothing about how well AnvayDB does in LongMemEval:**
the conversations are made up, and the models are stand-ins. It shows that the harness measures correctly.

| Measured | Result | Limit |
|---|---|---|
| Questions in the report of each backend | 70 | 70 |
| Questions that are missing | 0 | 0 |
| Hidden things that reached the server or the reader | 0 | 0 |
| Labels that differ from what the evidence says | 0 | 0 |
| Evidence missed at least in part, of 60 questions with each of the two searches | 56 of 120 | at least 1 |
| Correct without any memory, of those that need evidence | 0 | 0 |
| Correct with the whole history | 100% | 100% |

That evidence was missed is intended: only three events are given among others that repeat it. Otherwise it would not show
that a miss counts as wrong.

**To see whether the cases notice mistakes,** ten were built into the harness, one at a time. All were noticed. For one, a
direct test had to be added first, since it had been noticed only by luck.

## Not measured
- **The run with the 500 real questions.** It costs money and needs its own approval.
- No real reader, judge or embedding model was called. Their errors are imitated.
- That nothing hidden gets out is checked in what the stand-ins received. The gate cannot check it again from the record.

## Review
A separate Claude agent, which did not write the code, looked at the whole step once. Codex then reviewed it in eleven
passes, and the last change to the store on its own. No second person reviewed it (decision 0006). This record was
written by an AI assistant (Claude).

- **Claude:** 14 findings, all valid and fixed.
- **Codex:** 37 findings, of which 36 were fixed. The other asked that a run stops if AnvayDB is too slow or drops
  the connection. It runs on the same machine, so that is its own failure and counts as wrong (decision 0018).
- **The fixes of the eleventh pass had no further review.** They are in the harness of the benchmark, and tested.

## Machine
Measured on 2026-12-29 on the reserved development machine (decisions 0004 and 0006). No speed is measured in this step.

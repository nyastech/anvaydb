# V13a review

Decision: PASS

Commit tested: 4d3e529. The measurements ran on d7268d5, before a rebase that changed no file.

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

**What this change corrects:** if AnvayDB ended or dropped the connection, the run stopped and asked the question again
later. Now that counts as wrong. The run only stops if the server does not start, or if the embedding model failed or was too
slow. That is judged for each text and server by what the model sent, with the time and size limits of the server.

**To see whether the cases notice mistakes,** about eleven were built into the changed parts, one at a time. All were
noticed. The time limit of encrypted connections was only tried by hand.

## Not measured
- **The run with the 500 real questions.** It costs money and needs its own approval.
- No real reader, judge or embedding model was called. Their errors are imitated.
- That nothing hidden gets out is checked in what the stand-ins received. The gate cannot check it again from the record.

## Review
A separate Claude agent, which did not write the code, reviewed this change once. Codex then reviewed it twice. No
second person reviewed it (decision 0006). This record was written by an AI assistant (Claude).

- **CodeRabbit, on the change before:** 7 findings. 6 are fixed here. The other one is about two programs that make a
  Docker volume of the same name at the same moment.
- **Claude:** 10 findings, all settled, two of them by describing the behavior in decision 0018.
- **Codex:** 5 findings, all fixed.
- **The fixes of Codex's last two findings had no further review.** They are in the harness of the benchmark, and tested.

## Machine
Measured on 2026-12-29 on the reserved development machine (decisions 0004 and 0006). No speed is measured in this step.

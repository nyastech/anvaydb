# V08b review

Decision: PASS

Commit tested: e5f76f3, recorded on 7bcae43, which has the same files on top of the merged phase 6b

All cases pass. For 5,000 seeded answers of a stand-in for the model, what was accepted equalled
an independent check that shares no code with the server. The answers held 57,338 suggestions, good,
damaged and invented; 21,414 were accepted. The quote of each is in the text at the place given.

**This says nothing about how good the suggestions of a real model are.** None was asked. That is
left for the evaluation in phase 8.

There is no benchmark of speed, as the acceptance says: the time of an answer is that of the
model, and nothing runs unless somebody asks. V08a and V10a were measured again on the same
commit. The tests also show that captures, lookups and recalls go on while calls to the model hang.

`isolated` in the manifest refers to the machine during the tests, see "Machine".

## Text and hybrid recall
The workloads of V09a and V09b, run again on this commit. They also cover the last fixes of
V08a, after which they had not been run. The merge gate does not check them.

| Measured | Phase 6a | Now | Limit |
|---|---|---|---|
| Text recall, median p95 | 6.2 ms | 5.5 ms | 100 ms |
| Text recall, p99 | 7.4 ms | 7.1 ms | 1,200 ms |
| Hybrid recall, median p95 | 149.3 ms | 150.3 ms | 200 ms |
| Batch of seven scopes, median p95 | 181.4 ms | 184.0 ms | 350 ms |
| Capture during hybrid recall, median p95 | 8.7 ms | 9.1 ms | 20 ms |
| Failed recalls and results from outside the scopes | 0 | 0 | 0 |
| Changed text results on 2,000 frozen queries | 0 | 0 | 0 |

Capture speed and memory were not compared with phase 6a again.

## Machine
Measured on 2026-12-26 on the reserved development machine under decisions 0004 and
0006, not on a dedicated one: 4 ARM64 CPUs, 15 GiB of usable memory, network block
storage. PostgreSQL, Docker and the update timers were stopped. Processes identified as outside
the test averaged at most 0.2% of the CPU over any minute, measured every 10 seconds. Available
memory stayed above 10 GiB, without swapping.

## Review
A separate Claude agent, which did not write the code, reviewed the finished step (1fa2280) and
then Codex did, in seven passes. No second person reviewed this change (decision 0006).
This record was written by an AI assistant (Claude).

- **Claude:** 7 findings, all fixed. Among them: a caller that sent a body late and then left kept
  its place, and the checker of this evidence accepted impossible reports.
- **Codex:** 8 findings in six passes, all fixed. The most serious: the two permissions were
  checked one after the other, so the text could be sent to the model for a caller who never had
  both at once. The seventh pass, of e5f76f3, had none.

One of the fixes has no test of its own: all that comes before the model has 5 seconds, so that
a slow body or slow storage and a slow model cannot outlast the request.

## Known limits
- The text is sent to the endpoint that the operator chose. An erasure does not reach what it keeps.
- A quote shows where a suggestion comes from, and not that it is right.
- Asking twice pays twice.

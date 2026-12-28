# V05b review

Decision: PASS

Commit tested: c1688d7

All cases pass, and so do all 607 tests. No limit was changed after a measurement.

A million events in 100 workspaces, of which 5% were replaced and 3% removed again. The index was built three times.
Then one server answered 45,000 requests in 30 minutes, and 15,000 more at twice the rate in five.

| Measured | Result | Limit |
|---|---|---|
| Rebuild of the index, slowest of three | 179 s | 1,200 s |
| Events that differ between that and the index that followed | 0 | 0 |
| Search in the index alone, p95, worst build | 42.5 ms | 100 ms |
| Recall of one scope, p95 | 49.5 ms | 100 ms |
| Recall of seven scopes, p95 | 217.7 ms | 250 ms |
| Both kinds of recall, p99 | 191.9 ms | 1,200 ms |
| The same at twice the rate | 195.7 ms | 1,200 ms |
| Capture, p95 | 7.2 ms | 20 ms |
| Until a new event is found, p95, worse load | 626 ms | 5,000 ms |
| Until a recall finds something after a cold start, slowest of five | 3.5 s | 60 s |
| Peak memory of the server | 481 MiB | 2,048 MiB |
| Failed requests, unauthorized results, lost events, events not found exactly once | 0 | 0 |

**Recalls of seven scopes are the closest to their limit,** at 87% of it. At twice the rate, their p95 was 222 ms.

| In ms | p50 | p95 | p99 | p95 at twice the rate |
|---|---|---|---|---|
| Recall of one scope | 20.0 | 49.5 | 65.5 | 52.0 |
| Recall of seven scopes | 103.4 | 217.7 | 257.4 | 222.4 |
| Capture | 6.2 | 7.2 | 8.3 | 7.7 |
| New event found | 417 | 625 | 627 | 626 |

- **CPU time of the server:** 1,172 s in the 30 minutes, which is 0.65 of one CPU, and 387 s in the five minutes at
  twice the rate, which is 1.3 CPUs. The machine has four.
- **Disk space:** 439 bytes per event before the load, of which about 142 are the index, and 573 after it. The 12,000 new
  events added 140 MB, far more than their share. A shorter run with the same store showed no second index, and that
  the log of the database grows by about 6.6 KB per captured event, its recalls included. That explains some 80 MB. The
  rest was not looked into.
- All 12,000 captured events were there after the server was killed. 1,200 of them were looked for by their own word.

## Machine
Measured on 2026-12-28 on the reserved development machine under decisions 0004 and 0006, not on a dedicated
one: 4 ARM64 CPUs, 15 GiB of usable memory, network block storage. The manifest says `isolated` in that sense
only. PostgreSQL, Docker and the update timers were stopped. Processes outside the test averaged at most
0.3% of the CPU over any minute, measured every 10 seconds. Available memory stayed above 9.6 GiB, and at most
19 KiB per second were swapped, during the tests. The host of the machine took up to 12% of the CPU for at most
10 seconds at a time, and up to 9% during the benchmark.

## Review
A separate Claude agent, which did not write the code, looked at the whole step once. Codex then reviewed it in two
passes. No second person reviewed it (decision 0006). This record was written by an AI assistant (Claude).

- **Claude:** 5 findings and 4 minor points, all valid and fixed. The most important: the small load test had only empty
  answers, so it could not have shown a leak.
- **Codex:** 5 findings, all valid and fixed. The most important: the first recalls after a cold start were not checked for
  results of other tenants.
- **The fixes of the second pass had no further review.** They are a few lines in the benchmark and the gate, and make
  a limit stricter.
- CodeRabbit's later comments on the export of V12a are handled here too. The access that the demo profile renews after
  a move is only documented.

## Known limits
- The events are synthetic: made-up words from a vocabulary of 5,000, of which a few are very common, as in real text.
- There are no facts, beliefs or vectors in this store. V06a, V07 and V08a measure those on smaller ones.
- The load came from the same machine, so it also used some of its CPU.
- Killing the server is not a loss of power.
- The container cases ran on e0676bc, just before the last fixes, which do not change the server.

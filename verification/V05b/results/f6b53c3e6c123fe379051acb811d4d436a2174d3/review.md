# V05b review

Decision: PASS

Commit tested: f6b53c3

Measured again since the server has changed: copies of vectors that running searches still hold now count toward the memory
limit, and background jobs get 10 s to stop after an error. All cases pass, and so do all 626 tests and the container cases.
No limit was changed after a measurement.

A million events in 100 workspaces, of which 5% were replaced and 3% removed again. The index was built three times.
Then one server answered 45,000 requests in 30 minutes, and 15,000 more at twice the rate in five.

| Measured | Result | Limit | On c5683a7 |
|---|---|---|---|
| Rebuild of the index, slowest of three | 181 s | 1,200 s | 180 s |
| Events that differ between that and the index that followed | 0 | 0 | 0 |
| Search in the index alone, p95, worst build | 43.5 ms | 100 ms | 47.9 ms |
| Recall of one scope, p95 | 47.4 ms | 100 ms | 47.9 ms |
| Recall of seven scopes, p95 | 214.2 ms | 250 ms | 215.3 ms |
| The same at twice the rate, both kinds, p99 | 187.4 ms | 1,200 ms | 186.9 ms |
| Both kinds of recall, p99 | 188.5 ms | 1,200 ms | 189.1 ms |
| Capture, p95 | 6.3 ms | 20 ms | 7.2 ms |
| Until a new event is found, p95, worse load | 624 ms | 5,000 ms | 626 ms |
| Until a recall finds something after a cold start, slowest of five | 3.5 s | 60 s | 3.3 s |
| Peak memory of the server | 463 MiB | 2,048 MiB | 466 MiB |
| Failed requests, unauthorized results, lost events, events not found exactly once | 0 | 0 | 0 |

**Recalls of seven scopes are the closest to their limit,** at 86% of it.

- **CPU time of the server:** 1,160 s in the 30 minutes, which is 0.64 of one CPU, and 378 s in the five minutes at
  twice the rate, which is 1.3 CPUs. The machine has four.
- **Disk space:** 436 bytes per event before the load and 570 after it. The 12,000 new events added 141 MB, as before.
  Some 60 MB of that are still not explained.
- All 12,000 captured events were there after the server was killed. 1,200 of them were looked for by their own word.

## Machine
Measured on 2026-12-28 on the reserved development machine under decisions 0004 and 0006, not on a dedicated
one: 4 ARM64 CPUs, 15 GiB of usable memory, network block storage. The manifest says `isolated` in that sense
only. PostgreSQL, Docker and the update timers were stopped. Processes outside
the test averaged at most 0.2% of the CPU over any minute, measured every 10 seconds. Available memory stayed above
12 GiB, and at most 1 KiB per second were swapped. The host of the machine took up to 2% of the CPU for at most
10 seconds at a time.

## Review
This step changes little of what is measured here. A separate Claude agent, which did not write the code, looked at the
whole step once. Codex then reviewed it in six passes. No second person reviewed it (decision 0006). This record was
written by an AI assistant (Claude).

- **Claude:** 8 findings, all valid and fixed, except that two functions are still longer than the 25 lines that the
  project's guidelines ask for.
- **Codex:** 14 findings about the code, all valid and fixed. Those that matter here are about the memory limit: copies
  that running searches still hold were not counted right.
- **CodeRabbit** then made six points on the pull request. Five are fixed. One is about a copy that is still being
  read: it could exceed the memory limit while a search held an older one. The sixth asks to merge the check of new
  evidence before the step that needs it. That stays as it is, since the release runs the new check.
- **The fix of the last pass had no further review.** It is one line in a test.

## Known limits
- The events are synthetic: made-up words from a vocabulary of 5,000, of which a few are very common, as in real text.
- There are no facts, beliefs or vectors in this store. V06a, V06b, V07 and V08a measure those on smaller ones.
- The load came from the same machine, so it also used some of its CPU.
- Killing the server is not a loss of power.

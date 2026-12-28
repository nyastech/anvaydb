# V05b review

Decision: PASS

Commit tested: c5683a7

Measured again since the server has changed: large scopes of vectors get a copy in memory (V06b), and a server that was
replaced closes its store before it ends. All cases pass, and so do all 620 tests and the container cases. No limit was
changed after a measurement.

A million events in 100 workspaces, of which 5% were replaced and 3% removed again. The index was built three times.
Then one server answered 45,000 requests in 30 minutes, and 15,000 more at twice the rate in five.

| Measured | Result | Limit | On c1688d7 |
|---|---|---|---|
| Rebuild of the index, slowest of three | 180 s | 1,200 s | 179 s |
| Events that differ between that and the index that followed | 0 | 0 | 0 |
| Search in the index alone, p95, worst build | 47.9 ms | 100 ms | 42.5 ms |
| Recall of one scope, p95 | 47.9 ms | 100 ms | 49.5 ms |
| Recall of seven scopes, p95 | 215.3 ms | 250 ms | 217.7 ms |
| The same at twice the rate, both kinds, p99 | 186.9 ms | 1,200 ms | 195.7 ms |
| Both kinds of recall, p99 | 189.1 ms | 1,200 ms | 191.9 ms |
| Capture, p95 | 7.2 ms | 20 ms | 7.2 ms |
| Until a new event is found, p95, worse load | 626 ms | 5,000 ms | 626 ms |
| Until a recall finds something after a cold start, slowest of five | 3.3 s | 60 s | 3.5 s |
| Peak memory of the server | 466 MiB | 2,048 MiB | 481 MiB |
| Failed requests, unauthorized results, lost events, events not found exactly once | 0 | 0 | 0 |

**Recalls of seven scopes are the closest to their limit,** at 86% of it.

- **CPU time of the server:** 1,168 s in the 30 minutes, which is 0.65 of one CPU, and 380 s in the five minutes at
  twice the rate, which is 1.3 CPUs. The machine has four.
- **Disk space:** 436 bytes per event before the load and 576 after it. The 12,000 new events added 140 MB, as before.
  Some 60 MB of that are still not explained.
- All 12,000 captured events were there after the server was killed. 1,200 of them were looked for by their own word.

## Machine
Measured on 2026-12-28 on the reserved development machine under decisions 0004 and 0006, not on a dedicated
one: 4 ARM64 CPUs, 15 GiB of usable memory, network block storage. The manifest says `isolated` in that sense
only. PostgreSQL, Docker and the update timers were stopped. Processes outside the test averaged at most
0.2% of the CPU over any minute, measured every 10 seconds. Available memory stayed above 10.7 GiB, and at most
4 KiB per second were swapped. The host of the machine took up to 11% of the CPU for at most 10 seconds at a time.

## Review
A separate Claude agent, which did not write the code, looked at the whole step once. Codex then reviewed it in six
passes. No second person reviewed it (decision 0006). This record was written by an AI assistant (Claude).

- **Claude:** 8 findings, all valid and fixed. The most important: a write could get lost to a copy that was begun at the
  same moment.
- **Codex:** 15 findings, all valid and fixed. The most important: a search during a write could see changes that the
  store did not have yet, or mix two states. Most of the others are gaps in the memory limit.
- **The fixes of the last pass had no further review.** They are a few lines in the memory limit, with a test.

## Known limits
- The events are synthetic: made-up words from a vocabulary of 5,000, of which a few are very common, as in real text.
- There are no facts, beliefs or vectors in this store. V06a, V06b, V07 and V08a measure those on smaller ones.
- The load came from the same machine, so it also used some of its CPU.
- Killing the server is not a loss of power.

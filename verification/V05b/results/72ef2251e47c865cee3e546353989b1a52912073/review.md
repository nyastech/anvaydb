# V05b review

Decision: PASS

Commit tested: 72ef225

Measured again since the inputs have changed. The server itself only has one more message in its log. All cases pass, and
so do all 626 tests and the container cases. No limit was changed after a measurement.

A million events in 100 workspaces, of which 5% were replaced and 3% removed again. The index was built three times.
Then one server answered 45,000 requests in 30 minutes, and 15,000 more at twice the rate in five.

| Measured | Result | Limit | On f6b53c3 |
|---|---|---|---|
| Rebuild of the index, slowest of three | 181 s | 1,200 s | 181 s |
| Events that differ between that and the index that followed | 0 | 0 | 0 |
| Search in the index alone, p95, worst build | 49.8 ms | 100 ms | 43.5 ms |
| Recall of one scope, p95 | 45.8 ms | 100 ms | 47.4 ms |
| Recall of seven scopes, p95 | 212.8 ms | 250 ms | 214.2 ms |
| The same at twice the rate, both kinds, p99 | 185.3 ms | 1,200 ms | 187.4 ms |
| Both kinds of recall, p99 | 186.7 ms | 1,200 ms | 188.5 ms |
| Capture, p95 | 7.1 ms | 20 ms | 6.3 ms |
| Until a new event is found, p95, worse load | 625 ms | 5,000 ms | 624 ms |
| Until a recall finds something after a cold start, slowest of five | 3.4 s | 60 s | 3.5 s |
| Peak memory of the server | 465 MiB | 2,048 MiB | 463 MiB |
| Failed requests, unauthorized results, lost events, events not found exactly once | 0 | 0 | 0 |

**Recalls of seven scopes are the closest to their limit,** at 85% of it.

- **CPU time of the server:** 1,148 s in the 30 minutes, which is 0.64 of one CPU, and 380 s in the five minutes at
  twice the rate, which is 1.3 CPUs. The machine has four.
- **Disk space:** 455 bytes per event before the load and 569 after it. The 12,000 new events added 121 MB, against 141
  MB before. A part of that is still not explained.
- All 12,000 captured events were there after the server was killed. 1,200 of them were looked for by their own word.

## Machine
Measured on 2026-12-29 on the reserved development machine under decisions 0004 and 0006, not on a dedicated
one: 4 ARM64 CPUs, 15 GiB of usable memory, network block storage. The manifest says `isolated` in that sense
only. PostgreSQL, Docker and the update timers were stopped. Processes outside
the test averaged at most 0.3% of the CPU over any minute, measured every 10 seconds. Available memory stayed above
12 GiB, and at most 1 KiB per second were swapped. The host of the machine took up to 6% of the CPU for at most
10 seconds at a time.

## A test that failed once
The first full run ended with 625 of 626 tests: `v08a_07_20_a_crash_of_a_purge_does_not_bring_back_what_an_erased_review_had_replaced`
failed. The check after a compaction had said that a file may not have been rewritten. The server then does it again, so
nothing would have been called erased too early, but the test did not. Now it does. **The cause was not found:** it did
not happen again in some 700 tries. The store now logs which files were left. The run was then repeated from the start.

## Review
A separate Claude agent, which did not write the code, looked at the whole step once. Codex then reviewed it in eleven
passes, and the last change to the store on its own. No second person reviewed it (decision 0006). This record was
written by an AI assistant (Claude).

- **Claude:** 14 findings, all valid and fixed.
- **Codex:** 37 findings, of which 36 were fixed. All are about the harness, the crash test and the guide's test,
  and not about what is measured here.
- **The fixes of the eleventh pass had no further review.** They are in the harness of the benchmark, and tested.

## Known limits
- The events are synthetic: made-up words from a vocabulary of 5,000, of which a few are very common, as in real text.
- There are no facts, beliefs or vectors in this store. V06a, V06b, V07 and V08a measure those on smaller ones.
- The load came from the same machine, so it also used some of its CPU.
- Killing the server is not a loss of power.

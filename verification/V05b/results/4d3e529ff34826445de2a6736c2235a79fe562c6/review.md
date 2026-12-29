# V05b review

Decision: PASS

Commit tested: 4d3e529. The measurements ran on d7268d5, before a rebase that changed no file.

Measured again since the inputs have changed. The server itself has not. All cases pass, and so do all 626 tests and
the container cases. No limit was changed after a measurement.

A million events in 100 workspaces, of which 5% were replaced and 3% removed again. The index was built three times.
Then one server answered 45,000 requests in 30 minutes, and 15,000 more at twice the rate in five.

| Measured | Result | Limit | On 72ef225 |
|---|---|---|---|
| Rebuild of the index, slowest of three | 181 s | 1,200 s | 181 s |
| Events that differ between that and the index that followed | 0 | 0 | 0 |
| Search in the index alone, p95, worst build | 42.6 ms | 100 ms | 49.8 ms |
| Recall of one scope, p95 | 50.2 ms | 100 ms | 45.8 ms |
| Recall of seven scopes, p95 | 219.8 ms | 250 ms | 212.8 ms |
| The same at twice the rate, both kinds, p99 | 192.4 ms | 1,200 ms | 185.3 ms |
| Both kinds of recall, p99 | 194.0 ms | 1,200 ms | 186.7 ms |
| Capture, p95 | 7.0 ms | 20 ms | 7.1 ms |
| Until a new event is found, p95, worse load | 625 ms | 5,000 ms | 625 ms |
| Until a recall finds something after a cold start, slowest of five | 3.4 s | 60 s | 3.4 s |
| Peak memory of the server | 473 MiB | 2,048 MiB | 465 MiB |
| Failed requests, unauthorized results, lost events, events not found exactly once | 0 | 0 | 0 |

**Recalls of seven scopes are the closest to their limit,** at 88% of it. They took 3% longer than before, and those of one scope 10%, with the
same server code, so runs differ by about that much.

- **CPU time of the server:** 1,181 s in the 30 minutes, which is 0.66 of one CPU, and 391 s in the five minutes at
  twice the rate, which is 1.3 CPUs. The machine has four.
- **Disk space:** 441 bytes per event before the load and 574 after it. The 12,000 new events added 140 MB, against 121
  MB before. A part of that is still not explained.
- All 12,000 captured events were there after the server was killed. 1,200 of them were looked for by their own word.

## Machine
Measured on 2026-12-29 on the reserved development machine under decisions 0004 and 0006, not on a dedicated
one: 4 ARM64 CPUs, 15 GiB of usable memory, network block storage. The manifest says `isolated` in that sense
only. PostgreSQL, Docker and the update timers were stopped. Processes outside
the test averaged at most 0.2% of the CPU over any minute, measured every 10 seconds. Available memory stayed above
11 GiB, and at most 1 KiB per second were swapped. The host of the machine took up to 6% of the CPU for at most
10 seconds at a time.

## Review
A separate Claude agent, which did not write the code, reviewed this change once. Codex then reviewed it twice. No
second person reviewed it (decision 0006). This record was written by an AI assistant (Claude).

- **CodeRabbit, on the change before:** 7 findings. 6 are fixed here. The other one is about two programs that make a
  Docker volume of the same name at the same moment.
- **Claude:** 10 findings, all settled, two of them by describing the behavior in decision 0018.
- **Codex:** 5 findings, all fixed.
- **The fixes of Codex's last two findings had no further review.** They are in the harness of the benchmark, and tested.

## Known limits
- The events are synthetic: made-up words from a vocabulary of 5,000, of which a few are very common, as in real text.
- There are no facts, beliefs or vectors in this store. V06a, V06b, V07 and V08a measure those on smaller ones.
- The load came from the same machine, so it also used some of its CPU.
- Killing the server is not a loss of power.

# V06b review

Decision: PASS

Commit tested: c5683a7

All cases pass, and so do all 620 tests and the container cases. No limit was changed after a measurement.

**The plan had an HNSW graph here. This is exact search with small copies in memory instead** (decision 0016). The graph
was only measured, to compare.

| Measured | Result | Limit |
|---|---|---|
| Results that differ from a search without a copy, of 7,200 | 0 | 0 |
| Search among 100,000 vectors, p95, worst of four runs | 23.4 ms | 50 ms |
| Groups with a copy that were slower than without | 0 | 0 |
| Searches that had to compare with all vectors after all | 0% | 5% |
| First search of 100,000 vectors, which also makes the copy | 1.03 s | 3 s |
| Peak memory of a server with all copies | 457 MiB | 1,024 MiB |

p95 in ms, the worst of four runs. The graph is the one with the widest search (800), worse of two:

| Vectors | Without a copy | With a copy | HNSW | HNSW finds of the ten nearest | Graph built in |
|---|---|---|---|---|---|
| 100,000 | 296.8 | 23.4 | 9.3 | 94.0% | 322 s |
| 30,000 | 86.4 | 8.2 | 6.5 | 96.4% | 72 s |
| 10,000 | 29.4 | 3.5 | 4.3 | 98.1% | 17 s |
| 3,000 | 9.1 | 2.0 | 2.2 | 99.6% | 3 s |
| 1,000 | 3.3 | 1.5 | 1.0 | 100% | 1 s |
| 300 (gets no copy) | 1.1 | 1.0 | 0.4 | 100% | 0.2 s |

- **HNSW is not worse everywhere.** With 30,000 vectors it finds more than the 95% that the plan asks for and is a little
  faster. With 100,000 it is 14 ms faster, but stays below 95% at every width that was measured.
- The graph is measured in memory and alone, without the store. The searches with a copy include reading the store.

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
- The vectors are synthetic, so a graph may find more, or fewer, with those of a real model.
- No scope with more than 100,000 vectors was measured. The time grows with their number.
- The time of the provider that embeds the query is not included.
- The center and the tables of a copy take a little more memory than is counted.

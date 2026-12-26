# V10a review

Decision: PASS

Commit tested: 4dbf1bb

This replaces the record of ebcc86d. The code changed after it because of CodeRabbit's
review, so everything was measured again.

All cases pass. After 5,000 seeded captures, fact changes and erasures, every answer
equalled that of an independent model. Each of five runs held 100,000 events and
20,000 facts in 100 scopes, and took 5 captures and 20 recalls per second from 16
clients during 200 erasures of 1 event, 20 of 100 and one of 10,000.

| Measured | Result | Limit |
|---|---|---|
| Acknowledging 1 event, median p95 | 9.0 ms | 20 ms |
| Acknowledging 100 events, median p95 | 9.3 ms | 100 ms |
| Acknowledging 10,000 events, slowest | 85 ms | 1 s |
| Completing 10,000 events, slowest | 67 s | 2 min |
| Capture meanwhile, median p95 | 10.1 ms | 20 ms |
| Recall meanwhile, median p95 | 6.9 ms | 100 ms |
| Erased events returned after an acknowledgement | 0 | 0 |
| Failed requests | 0 | 0 |

Every erasure completed. Small ones are handled together with others that wait, so
under this load one event also took about 42 to 55 s (median), and at most 71 s. Peak
memory was 191 to 198 MiB.

## Recall and capture
The workloads of V09a and V09b, run again. The merge gate does not check these.

| Measured | Phase 5 | Now | Limit |
|---|---|---|---|
| Text recall, median p95 | 6.0 ms | 6.2 ms | 100 ms |
| Text recall, p99 | 7.5 ms | 7.4 ms | 1,200 ms |
| Hybrid recall, median p95 | 149.6 ms | 149.3 ms | 200 ms |
| Batch of seven scopes, median p95 | 181.8 ms | 181.4 ms | 350 ms |
| Hybrid recall and batch, p99 | 190 ms | 192 ms | 1,200 ms |
| Capture during hybrid recall, median p95 | 9.1 ms | 8.7 ms | 20 ms |
| Failed recalls and results from outside the scopes | 0 | 0 | 0 |
| Changed text results on 2,000 frozen queries | 0 | 0 | 0 |

## Cost to captures
Medians of five short paired runs against phase 5 (4a6e490). Both servers have the
provider where there is one.

| Clients, duplicates | Throughput | p95 | Peak memory, MiB | With provider: throughput | p95 | Peak memory, MiB |
|---|---|---|---|---|---|---|
| 16, fixed 5 per second | 0% | -4% | 74 to 77 | 0% | 0% | 77 to 79 |
| 1, none | 0% | +1% | 96 to 97 | 0% | +3% | 105 to 105 |
| 1, 50% | 0% | -2% | 95 to 97 | -2% | +2% | 104 to 102 |
| 8, none | 0% | -1% | 102 to 103 | -1% | +1% | 115 to 179 |
| 8, 50% | -1% | +1% | 101 to 125 | -2% | 0% | 132 to 135 |
| 32, none | -1% | 0% | 188 to 185 | +1% | -1% | 173 to 187 |
| 32, 50% | -1% | +2% | 137 to 139 | 0% | 0% | 156 to 158 |

With a provider, 8 clients and no duplicates, median peak memory rose by 56%; without
one, with 8 clients and 50% duplicates, by 24%. The plan allows 10%. Both 8-client
cases with a provider had already been repeated in 24 pairs on ebcc86d, with
PostgreSQL and Docker running. This was not repeated on the commit tested here:

| Duplicates | Median, MiB | Highest, MiB |
|---|---|---|
| none | 114 to 175 (+54%) | 194 to 193 |
| 50% | 131 to 149 (+14%) | 155 to 160 |

The increase is real. Without duplicates, runs of both versions either stay near 110
MiB or climb in steps to 145 to 195. The new version climbs more often: in 20 of 24
runs, before in 11. The highest peak is about the same. The steps come from the C
library's allocator, which keeps freed memory in up to 32 separate areas. Limited to
two (`MALLOC_ARENA_MAX=2`), no run of either version in one short test was above 68
MiB. Why the new version climbs more often was not found. This may also explain the
35% reported for phase 5. Setting the limit was left for later, since its effect on
speed must be measured first.

The container image is 21.4 MB (phase 5: 21.3). The container test passes.

## Machine
Measured on 2026-12-26 on the reserved development machine under decisions 0004
and 0006, not on a dedicated one: 4 ARM64 CPUs, 15 GiB of usable memory, network
block storage. The manifest says `isolated` in that sense only. PostgreSQL, Docker
and the update timers were stopped. The machine had restarted, with a larger disk,
since phase 5. The capture pairs measured both versions after that. The phase 5
figures for recall are from before.

Load was logged every 10 seconds. Processes identified as outside the test averaged
at most 0.8% of the CPU over any minute (limit 10%). CPU time that matched no
process is not in that figure. Available memory stayed above 10.5 GiB, and there was
no swapping.

## Review
A separate Claude agent, which did not write the code, reviewed the finished phase in
three rounds, and Codex then reviewed it, also in three.

- **Claude:** the first two rounds had ten valid findings each, all fixed. Of five in
  the third, three were fixed and one is a documented limit (a withdrawn, erased value
  can decide until its purge whether a claim has many values). It confirmed the fixes
  of the first round.
- **Codex:** the first round had three serious findings, all fixed: replaced files of
  the text index were not checked, a merge begun before an erasure could keep its
  text, and a damaged fact of an older store was skipped. Two of three in the second
  were fixed. The third, of ebcc86d, had none.

CodeRabbit then reviewed the pull request. Fixed after it:
- An erasure could be reported as complete while an older folder of the text index,
  which could not be deleted, still held its text. It now waits for that folder.
- A text the provider had refused was sent again after its event was erased.
- Folders are synced before replaced files count as gone.
- The checker accepted erasure runs that lasted 0 seconds.
- The Python client could wait slightly longer than its timeout.

Three of its points are now documented as limits: events that were not found are not
waited for, a list of facts that cannot be read holds back all scopes, and erasures of
different tenants share one rewriting of files.

Claude reviewed these fixes and had four valid findings, among them that an index
folder without a readable owner was skipped. All are fixed. Codex then had two serious
ones, both fixed: errors when inspecting a folder were overlooked, and the cleanup
followed links. Its last round, of 4dbf1bb, had none.

Not acted on:
- CodeRabbit asked for a barrier in the test of a merge during an erasure. Tantivy
  offers no hook for one. The test passed 80 times out of 80.
- CodeRabbit asked to merge the checker of V10a in its own pull request first, because
  the merge gate uses the checker of `main` and so fails here. The same was accepted
  for phase 5.
- Three models in use at the same time in a store of phase 4, with another change of
  model before any erasure, could leave vectors of a dropped set. Phase 4 was never
  released.
- Stores already listed by an earlier commit of this branch are not listed again. That
  commit was never merged.
- For a damaged fact, Codex suggested to block all erasures. Only those of its scope
  are blocked.

Codex also reviewed phase 5 after its merge. A damaged tenant record stopped a store
from opening, which is fixed here. Tenants without events never get a marker, which was
left: the extra write at startup cost two seeks per start and broke a crash test.

No second person reviewed this change (decision 0006). This record was written by an
AI assistant (Claude).

**Upgrade:** a server of an earlier version that crashed while deleting an old index can
leave a folder without an owner file. If it still has content, erasures do not complete
until someone deletes it. The log names the folder.

Not tested: errors when inspecting an index folder, the syncing of folders, restoring
an owner file after a failed deletion, the longer rest after files could not be
rewritten, time and memory to open a large store of an earlier version, files of
RocksDB in many levels as in much larger stores, real power loss, and a real embedding
provider.

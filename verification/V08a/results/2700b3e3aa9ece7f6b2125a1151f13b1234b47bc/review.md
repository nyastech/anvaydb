# V08a review

Decision: PASS

Commit tested: babe2a5, recorded on 2700b3e, which only drops older evidence of this branch

The section "Recall and capture against phase 6a" was measured on 5fa2e22, and not again. The
commits after it fix what the review of the pull request found (see "Review"). They touch
rare paths: a repeated capture, the note of an erasure before its purge, and beliefs with very
many reviews. All tests and the gated benchmarks were then run again. Two earlier runs, on 5fa2e22
and 1423f17, had met all limits as well, with similar figures.

All cases pass. After 5,000 seeded reviews, copies, changes of mind, promotions and
erasures, every answer equalled that of an independent model. Each of five runs held
100,000 events in 100 scopes, 20,000 of them reviews, and took 5 reviews and 20 recalls
per second from 16 clients.

| Measured | Result | Limit |
|---|---|---|
| Recall of events, facts, beliefs and episodes, median p95 | 9.2 ms | 100 ms |
| Capture of a review, median p95 | 9.0 ms | 20 ms |
| First answers after a review that lack its vote | 0 | 0 |
| Failed requests | 0 | 0 |
| Beliefs with votes that no readable event supports | 0 | 0 |
| Policies without a majority, or left without a review | 0 | 0 |

The highest p99 of a recall in one run was 10.9 ms (earlier runs: 14.3 and 12.0). Peak memory was 175 to 177 MiB.

## Does it help?
On 2,000 questions of a frozen split, whose lessons come from earlier campaigns:

| Measured | Recalls of events | Recalls of beliefs | Change, upper end of 95% interval | Limit |
|---|---|---|---|---|
| Proposed subjects that were then rejected | 15.3% | 3.3% | -10.3 points | 0 |
| Good subjects wrongly avoided | 5.8% | 2.3% | -2.4 points | +1 point |

What to know about these figures:
- **The data is synthetic.** It does not show how much real campaigns gain.
- Both sides got at most 10 items and 4,096 bytes, and the same fixed rule. The limit of
  10 was chosen on the same questions, as the one with the fewest repeated rejections for
  recalls of events, so it favours them.
- An earlier form of this benchmark gave the recalls of events a handicap. It was found
  in development and corrected before this run.
- The split was committed before the code of recall, but a draft of that code existed
  when it was written.
- The full split was also run during development, with the same result. It is therefore
  not a test on unseen data.
- The inference cost of 0 is not measured: no model is configured or used.

## Recall and capture against phase 6a
The workloads of V09a, V09b and V03a, run again. The merge gate does not check these.

| Measured | Phase 6a | Now | Limit |
|---|---|---|---|
| Text recall, median p95 | 6.2 ms | 5.9 ms | 100 ms |
| Text recall, p99 | 7.4 ms | 7.3 ms | 1,200 ms |
| Hybrid recall, median p95 | 149.3 ms | 150.1 ms | 200 ms |
| Batch of seven scopes, median p95 | 181.4 ms | 181.9 ms | 350 ms |
| Hybrid recall and batch, p99 | 192 ms | 192 ms | 1,200 ms |
| Capture during hybrid recall, median p95 | 8.7 ms | 8.7 ms | 20 ms |
| Failed recalls and results from outside the scopes | 0 | 0 | 0 |
| Changed text results on 2,000 frozen queries | 0 | 0 | 0 |

Captures, medians of five short paired runs against phase 6a (8d968ec). These events
are not reviews. Both servers have the provider where there is one.

| Clients, duplicates | Throughput | p95 | Peak memory, MiB | With provider: throughput | p95 | Peak memory, MiB |
|---|---|---|---|---|---|---|
| 16, fixed 5 per second | 0% | -2% | 76 to 77 | 0% | -2% | 78 to 77 |
| 1, none | 0% | -5% | 98 to 99 | +1% | -6% | 106 to 106 |
| 1, 50% | +1% | -2% | 96 to 101 | -2% | +2% | 103 to 106 |
| 8, none | 0% | 0% | 163 to 159 | +1% | +1% | 114 to 159 |
| 8, 50% | 0% | -2% | 136 to 101 | -1% | 0% | 134 to 142 |
| 32, none | 0% | -2% | 185 to 186 | 0% | +1% | 181 to 190 |
| 32, 50% | 0% | 0% | 137 to 137 | 0% | -1% | 152 to 159 |

With a provider, 8 clients and no duplicates, median peak memory was 39% higher in the
five pairs, beyond the plan's limit of 10%. Runs of both versions either stay near 110
MiB or climb to 145 to 195, as in phase 6a, so five are too few to compare. Both 8-client
cases with a provider were therefore repeated in 24 pairs, with PostgreSQL and Docker
running:

| Duplicates | Median, MiB | Highest, MiB |
|---|---|---|
| none | 175 to 177 (+1%) | 196 to 196 |
| 50% | 138 to 144 (+4%) | 158 to 158 |

So peak memory did not clearly rise. The cause of the climb is known from phase 6a: the
C library's allocator keeps freed memory. Limiting it is left for later.

The container image is 21.6 MB (phase 6a: 21.4). The container test passes.

## Machine
Measured on 2026-12-26 on the reserved development machine under decisions 0004 and
0006, not on a dedicated one: 4 ARM64 CPUs, 15 GiB of usable memory, network block
storage. The manifest says `isolated` in that sense only. PostgreSQL, Docker and the
update timers were stopped, except during the 24 pairs of memory runs.

Load was logged every 10 seconds in all runs. Processes identified as outside the test averaged at
most 0.8% of the CPU over any minute (limit 10%). CPU time that matched no process is
not in that figure. Available memory stayed above 10 GiB, with next to no swapping (at
most 1.2 KiB per second).

## Review
A separate Claude agent, which did not write the code, reviewed the finished step (97d173f)
and then Codex did, in six passes. No second person reviewed this change (decision 0006).
This record was written by an AI assistant (Claude).

- **Claude:** 17 findings, all valid. All were fixed in the code or the documents. The
  most serious: after a crash during a purge, an erasure could count as complete with the
  names of a belief still on disk.
- **Codex:** 14 findings in the first five passes, 11 of them fixed. Among them: a policy
  could be made while some reviews were unreadable, and a review restored later could bring back a
  decision whose replacement had been erased. The sixth pass, of b0aa12d, had none.
- **CodeRabbit,** on the pull request: 11 findings, 9 of them fixed. The most serious: if a
  purge crashed and a review of an earlier version was restored before the next start, a
  decision counted again although an erased one had replaced it.
- **Claude and Codex again,** on those fixes: Claude had 2 findings, both fixed. One was new
  with the fixes: a belief with more than 20,000 erased reviews showed its names until
  they were purged. Codex had 1, not acted on.

Not acted on:
- **Ranking by votes before the limit of a recall is applied.** A well-known belief that
  has little to do with the question would keep out the one that it is about. The order
  is documented instead.
- **Reading the markers of an earlier commit of this branch.** That form was never merged.
- **A default for a field that older erasure records lack.** That field came with this
  branch as well.

- **Votes of map-shaped decisions that an earlier commit of this branch may have stored**
  (Codex). No merged version has votes.
- **Asking for episodes can send the query to the embedding provider** (CodeRabbit). Episodes are found
  by the search for events, which sends it whenever a provider is configured.
- **Who may recall but not look up gets IDs of events that they cannot open** (CodeRabbit).
  The two permissions are separate on purpose, and the operator can grant both.

The first run of the CI failed in two tests: they listed files that the store deleted before
they were read. Now they list them again.

Two tests failed by chance in earlier full runs. A test of a merge during an erasure needs
both to overlap, and now tries up to 20 times. A test of retry delays compared two values that
are equal once in 256 runs, and now compares eight. All 401 tests passed in the run
recorded here.

**Upgrade:** opening a store with this version is one-way, since it adds a column family.

## Known limits
- The server cannot check that an agent names the true reviewer. A vote shows who captured it.
- After reviews are erased from a scope, an older review there that could not be read until
  then does not count. Its reviewer can send it again.
- If some reviews of an older store cannot be read, answers in their scope say that they
  may be incomplete, and nothing can be promoted from such a belief.
- A damaged record of where a review was placed keeps its erasure hidden but incomplete.
- Not measured: how long an answer takes while more than 20,000 erased reviews of one belief wait
  for their purge. Not tested:
  opening a large store of an earlier version, and real power loss.

# V08a review

Decision: PASS

Commit tested: e5f76f3, recorded on 7bcae43, which has the same files on top of the merged phase 6b

V08b adds suggested reviews and changes nothing about beliefs or erasures. V08a and V10a
were measured again because they belong to the same phase. The record of 2700b3e has
what is not repeated here: the comparison of captures and memory with phase 6a, the
reviews and the known limits.

All cases pass. After 5,000 seeded reviews, copies, changes of mind, promotions and
erasures, every answer equalled that of an independent model. Each of five runs held
100,000 events in 100 scopes, 20,000 of them reviews, and took 5 reviews and 20 recalls
per second from 16 clients.

| Measured | Result | Limit |
|---|---|---|
| Recall of events, facts, beliefs and episodes, median p95 | 8.4 ms | 100 ms |
| Capture of a review, median p95 | 8.6 ms | 20 ms |
| First answers after a review that lack its vote | 0 | 0 |
| Failed requests | 0 | 0 |
| Beliefs with votes that no readable event supports | 0 | 0 |
| Policies without a majority, or left without a review | 0 | 0 |

The highest p99 of a recall in one run was 12.2 ms (earlier runs: 10.9 to 14.3). Peak memory was 173 to 176 MiB.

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

Text and hybrid recall were run again too. See the review of V08b.

## Machine
Measured on 2026-12-26 on the reserved development machine under decisions 0004 and
0006, not on a dedicated one: 4 ARM64 CPUs, 15 GiB of usable memory, network block
storage. The manifest says `isolated` in that sense only. PostgreSQL, Docker and the
update timers were stopped. Processes identified as outside the test averaged at most 0.2% of
the CPU over any minute, measured every 10 seconds. Available memory stayed above 10 GiB,
without swapping.

## Review
See the review of V08b for the changes since then. No second person reviewed them
(decision 0006). This record was written by an AI assistant (Claude).

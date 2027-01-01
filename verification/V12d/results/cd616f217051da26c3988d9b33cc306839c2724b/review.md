# V12d review

Decision: PASS

Commit tested: cd616f2

All cases pass. No limit was changed after a measurement. **This used a stand-in for S3 on the same machine. It looks at the keys but
checks no signature. Real S3, real keys that end and a hosted server were not tried.**

| Measured | Result | Limit |
|---|---|---|
| Changes of the keys for the ledger and the mark, each followed by a change of access | 100 | 100 |
| Requests refused because of their keys | 0 | 0 |
| Changes that were not stored outside | 0 | 0 |
| Slowest change, from the command until nothing was pending | 274 ms | 5,000 ms |

**Since the record before, no code of the server changed.** One test was added, one no longer counts on two seconds being enough for four
requests to arrive, and the guides were corrected.

**To see whether the tests notice mistakes,** 11 were built in for the record before, one at a time. All were noticed: the file with keys is read only once, the
last keys are not kept, secrets are not hidden, a checkpoint counts for a command that came after it began, a command does not wake
the server, a command after a failure has to wait, access can be changed while the server waits, the server gives up waiting at the
first failure, the address is not held, older checkpoints that stay count as a failure, and a store without its mark counts as
confirmed. For this record, one more was built in: two reads of the file at once may end in any order. The new test noticed it.

## Not tested
- Real S3, and how AWS writes and renews such files.
- A bucket that refuses overwrites by its own rules.

## Known limits
- Keys that end during a request fail that request. What failed is tried again.
- The server hides the last 100 sets of keys in its messages. A request that still runs after 100 later changes could show its own.
- Two servers from one copy of a disk are still told apart only as decision 0013 says. Waiting for the mark does not change that.

## Review
A separate Claude agent, which did not write the code, reviewed this step once. Codex then reviewed it three times. No second person
reviewed it (decision 0006). This record was written by an AI assistant (Claude).

- **Claude:** 5 findings, all fixed. The most important: a second server could take the address of one that was still starting or waiting.
  It also named cases that the tests did not cover completely. The tests were extended.
- **Codex:** 4 findings, 3 fixed. The most important: a store whose mark was missing was told to be confirmed.
- **Rejected:** keys could be shown in a message after 100 changes of keys during one request. Requests end after minutes at most, and
  keys change about once an hour.
- **Codex's third review** was about the fix of its last finding and the changes since. It found nothing.
- **CodeRabbit:** 6 findings, all fixed. One was about a test, the others about the guides and decision 0023. The most important: the
  guide stopped the server and then used a command that needs it.

## Machine
Measured on 2027-01-01 on the reserved development machine (decisions 0004 and 0006). PostgreSQL, Docker and the update timers
were paused.

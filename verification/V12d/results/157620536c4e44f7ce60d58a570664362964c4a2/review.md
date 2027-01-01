# V12d review

Decision: PASS

Commit tested: 1576205

All cases pass. No limit was changed after a measurement. **This used a stand-in for S3 on the same machine. It looks at the keys but
checks no signature. Real S3, real keys that end and a hosted server were not tried.**

| Measured | Result | Limit |
|---|---|---|
| Changes of the keys for the ledger and the mark, each followed by a change of access | 100 | 100 |
| Requests refused because of their keys | 0 | 0 |
| Changes that were not stored outside | 0 | 0 |
| Slowest change, from the command until nothing was pending | 270 ms | 5,000 ms |

**To see whether the tests notice mistakes,** 11 were built in, one at a time. All were noticed: the file with keys is read only once, the
last keys are not kept, secrets are not hidden, a checkpoint counts for a command that came after it began, a command does not wake
the server, a command after a failure has to wait, access can be changed while the server waits, the server gives up waiting at the
first failure, the address is not held, older checkpoints that stay count as a failure, and a store without its mark counts as
confirmed.

## Not tested
- Real S3, and how AWS writes and renews such files.
- Two reads of the file at once, where the slower one has the older keys. The fix for that has no test of its own.
- A bucket that refuses overwrites by its own rules.

## Known limits
- Keys that end during a request fail that request. What failed is tried again.
- The server hides the last 100 sets of keys in its messages. A request that still runs after 100 later changes could show its own.
- Two servers from one copy of a disk are still told apart only as decision 0013 says. Waiting for the mark does not change that.

## Review
A separate Claude agent, which did not write the code, reviewed this step once. Codex then reviewed it twice. No second person
reviewed it (decision 0006). This record was written by an AI assistant (Claude).

- **Claude:** 5 findings, all fixed. The most important: a second server could take the address of one that was still starting or waiting.
  It also named cases that the tests did not cover completely. The tests were extended.
- **Codex:** 4 findings, 3 fixed. The most important: a store whose mark was missing was told to be confirmed.
- **Rejected:** keys could be shown in a message after 100 changes of keys during one request. Requests end after minutes at most, and
  keys change about once an hour.
- **The fix of Codex's last finding had no further review.** Reading the file and taking its keys is now one step, so that a slow read
  cannot bring old keys back.

## Machine
Measured on 2027-01-01 on the reserved development machine (decisions 0004 and 0006). PostgreSQL, Docker and the update timers
were paused.

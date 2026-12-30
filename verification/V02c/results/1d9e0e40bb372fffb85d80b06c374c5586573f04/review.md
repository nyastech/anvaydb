# V02c review

Decision: PASS

Commit tested: 1d9e0e4. The management of access and its tests are the same as in the record before. The server changed in one place:
its text index deletes unfinished files before it writes. This ran again because the evidence of the phase that is open has to
be for the exact files.

All cases pass. No limit was changed after a measurement.

| Measured | Result | Limit |
|---|---|---|
| Seeded changes and checks of access that differ from the reference | 0 of 10,000 | 0 |
| Tokens replaced while four clients send requests | 200 | 200 |
| Requests refused although their token was valid | 0 | 0 |
| Requests answered that began after their token was withdrawn | 0 | 0 |
| Slowest replacement, with both commands | 78.0 ms | 1,000 ms |

The slowest replacement took 237 ms in the record before, with the same server, and 82.8 ms in the one before that. The cause
of the slow one was not looked for.

About 39% of the checks against the reference expect access, so both answers are tested.

**To see whether the tests notice mistakes,** 15 were built in, one at a time. 13 were noticed. The other two are about the
first point below.

## Not tested
- A tenant that is made while a list of all tenants is read. The list comes from one snapshot, but two durable changes would
  have to fall between two reads to show a mistake.

## Known limits
- Whoever can use the data folder as the user of the server can change access. That is intended (decision 0019).
- Removing an actor reads all tokens that the store ever had. Replacing one does not.
- A withdrawal reaches the copy outside a moment later. Until then `pending` is not 0, and a restore would not know of it.

## Review
A separate Claude agent, which did not write the code, reviewed this change once. Codex then reviewed it seven times. No
second person reviewed it (decision 0006). This record was written by an AI assistant (Claude).

- **Claude:** 9 findings, all fixed. The most important: a token that was made while its actor was removed stayed valid.
- **Codex:** 16 findings. 15 are fixed. The most important: a link in the data folder could lead a command to another store.
- **Rejected:** a grant that ends in the moment in which a token is made does not stop that. The result is the same as
  making the token a moment earlier, which is allowed. It can do nothing without a grant.
- **The tests** found one more, which no reviewer saw. Every read of several records had come to use a snapshot, and a test of
  erasures that looks at the files then failed in 211 of 259 runs. Now only the list of access uses one, and it failed in
  none of 209.
- **The fixes of Codex's last two findings had no further review.** A command is not sent any more once its sender has given
  up, and one that is too long is also refused without a server. Both are tested.

## Machine
Measured on 2026-12-30 on the reserved development machine (decisions 0004 and 0006). Its services were paused.

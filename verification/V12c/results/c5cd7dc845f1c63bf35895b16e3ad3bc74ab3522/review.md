# V12c review

Decision: PASS

Commit tested: c5cd7dc

All cases pass. No limit was changed after a measurement. **This says nothing about a server on Nyas, a real network or a public
certificate authority.** The clients ran on the same machine, and the certificates sign themselves.

**This is from the second full run.** In the first one, a test of V12d failed (see there). All numbers of this step were within their limits then
too. The version is now 0.1.0-alpha.4, and no code of the server changed since the record before.

| Measured | Result | Limit |
|---|---|---|
| Requests, each over a new encrypted connection | 500 | 500 |
| Clients that held a place meanwhile and said nothing | 100 | 100 |
| Requests that failed | 0 | 0 |
| Slowest request, with its handshake | 41.7 ms | 2,000 ms |

The test is the same as in the record before. Since #23, the server changed: it lets clients connect only once it can answer (V12d). This ran
again because the evidence of the phase that is open has to be for the exact files.

**Two checks are stricter than they were at first.** The test of a client that reads nothing now fails if the server leaves the
connection open. The gate accepts the silent clients and the answers only from one run. The record before was from one run too.

**To see whether the tests notice mistakes,** 16 were built in for an earlier record, one at a time. 15 were noticed. The other one was about the order in
which the rights of a first setup are named. It cannot be made any more, since the store now takes them as a set.
Four of the 16 were about the first setup before its last change, and were not repeated after it.

**By hand, for an earlier record:** the published 0.1.0-alpha.2 listed the access of a store in which a token was replaced. The way in which the store notes that
changed once more after that. The program was taken out of the image and started on this ARM machine, encrypted and with
a first setup. It also started on Ubuntu 24.04 in a container.

## Not tested
- The release workflow, which runs only for a tag. Its script was run here, on ARM only.
- A certificate with others between it and its authority.
- A flood of new connections. A client can still take all places, for 10 seconds each.

## Known limits
- A new certificate needs a restart.
- The server cannot tell whether a token that it is given is random.
- Many clients refuse a certificate that says that it is an authority, which is what `openssl req -x509` makes by default. The
  guide has a command that does not.

## Review
A separate Claude agent, which did not write the code, reviewed this step once. Codex then reviewed it five times. No
second person reviewed it (decision 0006). This record was written by an AI assistant (Claude).

- **Claude:** 7 findings, all fixed. The most important: a repeated setup with fewer rights said that it was done, although the
  actor kept the others.
- **Codex:** 9 findings, all fixed. The most important: the Python client trusted all that the system trusts if `ca_file` was
  empty. Most of the others were about what counts as the same call again. The store now notes that with the token.
- **The fixes of Codex's last two findings had no further review.** One is in the guide, about the certificate for the health
  check. The other is in the script for releases, which left an empty Docker volume behind.

- **CodeRabbit:** 2 findings, both fixed. They are the two stricter checks above.
- **The release 0.1.0-alpha.3:** another Claude agent had 2 findings about the guides, and Codex 2 more in two rounds, one about each of the guide and the
  gate. All are fixed, and the second round of Codex found nothing.

## Machine
Measured on 2027-01-01 on the reserved development machine (decisions 0004 and 0006). PostgreSQL, Docker and the update timers
were paused.

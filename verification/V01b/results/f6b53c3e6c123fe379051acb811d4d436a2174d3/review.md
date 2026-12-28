# V01b review

Decision: PASS

Commit tested: f6b53c3

All cases pass. No limit was changed after a measurement.

| Measured | Result | Limit |
|---|---|---|
| Clean installs from source that succeeded | 5 of 5 | 5 of 5 |
| Compiled dependencies that were reused | 0 | 0 |
| Start of the installed server, slowest of five | 206 ms | 5,000 ms |
| Memory of that server when idle, highest of five | 58.6 MiB | 256 MiB |
| Start of the image on an empty volume, slowest of five | 458 ms | 5,000 ms |
| Memory of the image when idle, highest of five | 22.7 MiB | 256 MiB |
| Size of the image, without compression | 23.2 MiB | 100 MiB |

**The commands of the install guide were run as they are written,** on an image that was built here. Checking the
signature was left out, since there is no signed image yet.

## What only the first release can show
- **The release workflow has never run.** It runs only for a tag. Its parts were tried here: the files of a release
  twice, and joining the two images and naming the result with a local registry. Signing was not tried.
- **The image for AMD64 was not built here.** This machine is ARM64. The workflow tests each of the two before it
  gets a name.
- **Nobody else has installed it yet.** Someone has to do that on another machine with nothing but the guide before 0.1
  is announced.

## Machine
Measured on 2026-12-28 on the reserved development machine under decisions 0004 and 0006, not on a dedicated
one: 4 ARM64 CPUs, 15 GiB of usable memory, network block storage. The manifest says `isolated` in that sense
only. PostgreSQL, Docker and the update timers were stopped for the installs from source.
The container cases need Docker, so they ran before that, and the load was not logged then. Processes outside
the test averaged at most 0.2% of the CPU over any minute, measured every 10 seconds. Available memory stayed above
11 GiB, and at most 2 KiB per second were swapped. The host of the machine took up to 5% of the CPU for at most
10 seconds at a time.

## Tests that sometimes failed
All 626 tests passed. Two had failed in CI before, `v12a_12` and `v08b_04`: they asked before the index had what they
looked for. The server was right. To find all such tests, those of the server were run with an indexer that was 1.5 s
slow, and three more places were changed. Now all 129 pass that way too.

## Review
A separate Claude agent, which did not write the code, looked at the whole step once. Codex then reviewed it in six
passes. No second person reviewed it (decision 0006). This record was written by an AI assistant (Claude).

- **Claude:** 8 findings, all valid and fixed, except that two functions are still longer than the 25 lines that the
  project's guidelines ask for. The most important: the first release would have got stuck, since a new package is private.
- **Codex:** 14 findings about the code, all valid and fixed. The most important: the guide could have started another
  image than the one whose signature was checked, and could have removed files or Docker data of the reader.
- **CodeRabbit** then made six points on the pull request. Five are fixed. One is about a copy that is still being
  read: it could exceed the memory limit while a search held an older one. The sixth asks to merge the check of new
  evidence before the step that needs it. That stays as it is, since the release runs the new check.
- **The fix of the last pass had no further review.** It is one line in a test.

# V01b review

Decision: PASS

Commit tested: 72ef225

All cases pass. No limit was changed after a measurement.

| Measured | Result | Limit |
|---|---|---|
| Clean installs from source that succeeded | 5 of 5 | 5 of 5 |
| Compiled dependencies that were reused | 0 | 0 |
| Start of the installed server, slowest of five | 202 ms | 5,000 ms |
| Memory of that server when idle, highest of five | 58.7 MiB | 256 MiB |
| Start of the image on an empty volume, slowest of five | 456 ms | 5,000 ms |
| Memory of the image when idle, highest of five | 22.2 MiB | 256 MiB |
| Size of the image, without compression | 23.2 MiB | 100 MiB |

**The commands of the install guide were run as they are written,** on an image that was built here. Checking the
signature was left out, since that image has none.

## The first release
`0.1.0-alpha.1` was published on 2026-12-29, from the commit before this change.
- **The release workflow** built, tested and signed the images for AMD64 and ARM64. Its last job followed the guide on a
  new machine without a login, with the check of the signature. It failed at first, as expected, since a new package is
  private.
- **The maintainer installed it on another machine** with the guide: macOS on x86_64, Docker 29.8.2. The signature was
  valid, and the event was found, also after a restart. Nobody outside the project has reported an install yet.
- **To improve in the guide:** zsh can offer to correct its helper `ask` to `awk`.

## Machine
Measured on 2026-12-29 on the reserved development machine under decisions 0004 and 0006, not on a dedicated
one: 4 ARM64 CPUs, 15 GiB of usable memory, network block storage. The manifest says `isolated` in that sense
only. PostgreSQL, Docker and the update timers were stopped for the installs from source.
The container cases need Docker, so they ran before that, and the load was not logged then. Processes outside
the test averaged at most 1.5% of the CPU over any minute, measured every 10 seconds. Available memory stayed above
10 GiB, and at most 58 KiB per second were swapped. The host of the machine took up to 6% of the CPU for at most
10 seconds at a time.

## A test that failed once
The first full run ended with 625 of 626 tests: `v08a_07_20_a_crash_of_a_purge_does_not_bring_back_what_an_erased_review_had_replaced`
failed. The check after a compaction had said that a file may not have been rewritten. The server then does it again, so
nothing would have been called erased too early, but the test did not. Now it does. **The cause was not found:** it did
not happen again in some 700 tries. The store now logs which files were left. The run was then repeated from the start.

## Review
A separate Claude agent, which did not write the code, looked at the whole step once. Codex then reviewed it in eleven
passes, and the last change to the store on its own. No second person reviewed it (decision 0006). This record was
written by an AI assistant (Claude).

- **Claude:** 14 findings, all valid and fixed.
- **Codex:** 37 findings, of which 36 were fixed. All are about the harness, the crash test and the guide's test,
  and not about what is measured here.
- **The fixes of the eleventh pass had no further review.** They are in the harness of the benchmark, and tested.

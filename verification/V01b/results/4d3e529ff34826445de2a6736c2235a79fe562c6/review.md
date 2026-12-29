# V01b review

Decision: PASS

Commit tested: 4d3e529. The measurements ran on d7268d5, before a rebase that changed no file.

All cases pass. No limit was changed after a measurement.

| Measured | Result | Limit |
|---|---|---|
| Clean installs from source that succeeded | 5 of 5 | 5 of 5 |
| Compiled dependencies that were reused | 0 | 0 |
| Start of the installed server, slowest of five | 198 ms | 5,000 ms |
| Memory of that server when idle, highest of five | 60.6 MiB | 256 MiB |
| Start of the image on an empty volume, slowest of five | 516 ms | 5,000 ms |
| Memory of the image when idle, highest of five | 22.2 MiB | 256 MiB |
| Size of the image, without compression | 23.2 MiB | 100 MiB |

**The commands of the install guide were run as they are written,** on an image that was built here. Checking the
signature was left out, since that image has none.

The guide now says that macOS on x86_64 was tried, and its helper `ask` is called `call_api`, since zsh could offer to
correct `ask` to `awk`.

## Machine
Measured on 2026-12-29 on the reserved development machine under decisions 0004 and 0006, not on a dedicated
one: 4 ARM64 CPUs, 15 GiB of usable memory, network block storage. The manifest says `isolated` in that sense
only. PostgreSQL, Docker and the update timers were stopped for the installs from source.
The container cases need Docker, so they ran before that. Docker and the containers used up to 12% of the CPU over a
minute then, and other programs little. During the installs, processes outside
the test averaged at most 0.9% of the CPU over any minute, measured every 10 seconds. Available memory stayed above
10 GiB, and at most 75 KiB per second were swapped. The host of the machine took up to 7% of the CPU for at most
10 seconds at a time.

## Review
A separate Claude agent, which did not write the code, reviewed this change once. Codex then reviewed it twice. No
second person reviewed it (decision 0006). This record was written by an AI assistant (Claude).

- **CodeRabbit, on the change before:** 7 findings. 6 are fixed here. The other one is about two programs that make a
  Docker volume of the same name at the same moment.
- **Claude:** 10 findings, all settled, two of them by describing the behavior in decision 0018.
- **Codex:** 5 findings, all fixed.
- **The fixes of Codex's last two findings had no further review.** They are in the harness of the benchmark, and tested.

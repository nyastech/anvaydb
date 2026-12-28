# V12a review

Decision: PASS

Commit tested: 6154d55

All cases pass. The full disks of V12a-07 and the move without a network of V12a-12 ran in containers, on the same
commit just before the services were stopped. The other cases are part of the test suite.

200 random histories with 518 corrections, 225 policies and 742 erasures were exported and imported. No answer
differed, and nothing erased was in a file or an answer. The 200 restored histories of V10b are exported and
imported too.

A store with 100,000 events and 20,000 facts in 100 scopes and four tenants lost 1,000 events to erasures. Then each
tenant was exported and imported on its own, one after another. This was done five times.

| Measured, all four tenants together | Result | Limit |
|---|---|---|
| Export, import and the index after them, slowest | 35.1 s | 15 min |
| of that, `anvaydb export` | 5.6 s | |
| `anvaydb import` | 6.4 s | |
| the start of the new server until it finds everything | 23.2 s | |
| Size of the files, in sizes of the store (35 MiB) | 1.84 | 3 |
| Records, events or facts that differ | 0 | 0 |
| Erased events that came back | 0 | 0 |

- 200 of the events left were looked for in each run in every way there is. All events and facts were compared.
- The files stayed on one disk. **The time to copy them to another machine comes on top.**
- The source plan sets no limit. These are from `acceptance.md`, and were not changed after a measurement.

## Machine
Measured on 2026-12-27 on the reserved development machine under decisions 0004 and 0006, not on a dedicated
one: 4 ARM64 CPUs, 15 GiB of usable memory, network block storage. The manifest says `isolated` in that sense
only. PostgreSQL, Docker and the update timers were stopped. Processes outside the test averaged at most
0.2% of the CPU over any minute, measured every 10 seconds. Available memory stayed above 10.3 GiB, and at
most 2 KiB per second were swapped. The host of the machine took up to 3% of the CPU for at most 10 seconds at a time.

## Review
A separate Claude agent, which did not write the code, looked at the whole step once. Codex then reviewed it in 12
passes, and CodeRabbit once. No second person reviewed it (decision 0006). This record was written by an AI assistant (Claude).

- **Claude:** 6 findings, all valid, and some minor points. All are fixed but one part of one, see below. The most
  important: some lost records were left out of an export without a word, though others named them.
- **Codex:** 26 different findings. 23 are fixed and three rejected. The most important: two imports to one folder could mix
  their tenants, what a damaged store still had of an erased event could be exported, and a damaged grant
  could give access to somebody else.
- **CodeRabbit:** 9 findings, all valid. Seven are fixed. The most important: an import to the folder of an unfinished
  restore removed what that had copied. Two are documented instead, see below.
- **The gate first refused the evidence of e6ba243,** which was then taken out. The gate runs as it is on `main`, and took
  this step for V11 because of a name in its workload. That name is changed. The limits are the same.
- **One finding was about a fix of an earlier one.** A healthy store that had been restored could no longer be
  exported. The random histories of V10b now cover that.

Rejected, with reasons:
- **The number of the last change of a scope of which nothing is left is not exported.** It tells whether an index can
  still have something that is deleted. A new index never had it.
- **A forged log in which one erased event is stored twice instead of another erased one.** It needs a forger who also
  makes the checksums fit, and changes no answer. For events that are still there, it is refused.
- **A forged number in an old version of a fact, of a change that is not of this fact.** The same. The number only
  tells versions apart.
- From the first review: times far in the future are taken from a forged file. Decision 0015 says so.

## Known limits
- **`anvaydb serve` gives nobody access to another tenant than the demo one yet.** An import of another tenant is only for
  programs that use the storage library. The README says so.
- **Do not open an imported store with a build from before this step.** After `--identities`, that could repair a damaged
  vote under the earlier name of its reviewer.
- **An export is a copy that later erasures do not reach.** It is not encrypted.
- Checksums find damage, not forgery. Import only what you trust.
- Nothing notices the loss of a grant, of one of several versions of a fact, of the key of an erased event, or of the
  key of a change without sources.
- It is always a whole tenant, the server has to be stopped, and nothing is merged into a store that has data.
- Not tested: an import with an embedding provider, a loss of power, and exports of a later version.

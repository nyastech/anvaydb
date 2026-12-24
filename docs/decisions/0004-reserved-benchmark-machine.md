# 0004: Reserving the development machine for phase 1 evidence

Status: accepted by the project owner on 2026-12-24, before any acceptance run.

The plan asks for a dedicated benchmark machine and treats results from the
shared development machine as development data. For phase 1 only, that
development machine may produce acceptance evidence while it is reserved: 4
ARM64 CPUs, 15 GiB of usable memory and SSD-backed network block storage.

This is weaker than a dedicated machine. Idle interactive sessions and basic
system services stay running, so each review record must name this decision.
Every acceptance limit is unchanged.

## Conditions
- Nobody starts builds, tests or other heavy work during the run.
- PostgreSQL, Docker and automatic update timers are stopped, then restored.
- CPU, memory, swap and disk activity are logged for the whole run.

## When a run is rejected
These rules were fixed before measuring. The benchmark is rejected and repeated
in full, whatever its result, if during it:
- programs outside the test together average more than 10% of the machine's CPU
  over any whole minute, or
- available memory falls below 4 GiB, or
- swapping, in and out together, averages more than 1 MiB/s over any whole
  minute.

If a quiet run cannot be obtained, V03a stays BLOCKED until a dedicated machine
is available. A run that is quiet but misses a limit is a FAIL, not noise.

Later phases need a dedicated machine or a new decision. Decision 0006 extends
this to phases 2 and 3.

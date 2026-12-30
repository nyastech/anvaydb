# 0021: Moving from another memory service

Status: accepted. Tested by V13b with a stand-in for the other service. **No real one, no live traffic and no customer data
were used.**

## Decision
- The tools are a part of the Python client, not of the server. What they need is one transaction with the application's own
  data, and the server has no part in that.
- **An outbox in the application's database.** An event is there exactly if the review is. Each backend has its own delivery,
  with its own attempts, so one that is down holds up nothing else.
- An event has one key for all backends. A request whose answer was lost is sent again with it. AnvayDB stores it once. The
  adapter of the other service has to do the same, since we cannot do it from outside.
- Refused items stay, and hold back the watermark, until somebody retries them or accepts the gap with a reason.
- **An erasure waits for its event.** If nobody knows whether the event arrived, it is sent again to learn its ID, and then
  erased. This is the only way to be sure. The content leaves the outbox when all backends have confirmed.
- A check notes its result for each event. A later check that stops early cannot hide an earlier problem, and what arrived
  before a check but was left out blocks the switch.
- Reads switch for one tenant at a time. The tool refuses until deliveries, history, check and comparisons are complete. The
  way back has the same rules, except for comparisons.
- A hit that the tenant may not see blocks the switch, or stops the reads if it was served. No answer is better than one from
  another tenant.
- There is no adapter for CortexDB. We have no confirmed description of what its interface promises about repeated requests
  and erasures. A guess would look like something that was tested.

## Limits
- **SQLite only.** It lets one transaction write at a time, so numbers appear in order. In PostgreSQL a transaction with a lower
  number can appear later, below a watermark that was already passed.
- The tools know only what goes through them. They cannot see what the other service has beyond that.
- Events stay in the outbox as long as the move lasts, since the check needs them.
- The check reads one event at a time.
- A worker that takes longer than its lease may store an event again after it was erased. When it returns, that is erased too,
  or somebody has to look for it if its answer was lost.
  **If it dies instead, that copy stays, and no check finds it.** So a request has to end before the lease does. AnvayDB
  itself refuses such an event.
- Nothing may be waiting when reads switch, so a tenant with much traffic needs several tries.
- Whether a scope is right is decided by comparing its name with the ones that the caller named.

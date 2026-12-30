# V13b acceptance

- All cases pass.
- Two tenants move to a real AnvayDB server and back, with at least 1,500 events that stay, 40 erasures and 100 faults. Each kind
  of fault happens: a request that fails, a lost answer, a worker that dies, and a killed server.
- What the services have in the end is compared with what the application has, without asking the outbox. AnvayDB's part is read
  from an export.
- No event is lost, stored twice or left after an erasure, and the content of no erased event is left in the outbox.
- The comparisons find at least 500 hits. None is one that the tenant may not see or that the outbox does not know, and each switch that comes too early is refused.

**This says nothing about CortexDB itself, live traffic or real data.** The other service is a stand-in in the same process.
Those are steps of their own, and each needs its own approval.

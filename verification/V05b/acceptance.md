# V05b acceptance

The limits were set before the first complete measurement. Those of requests, captures and the index are the
budgets of the source plan. It has none for rebuilds, starts and memory, so these are ours.

- All cases pass.
- A million events over 100 unevenly sized workspaces. In each of three builds, an index that followed the changes
  and a fresh rebuild hold the same. The slowest rebuild takes at most 20 minutes, which is what V05a allows
  for each event, and the worst query p95 is at most 100 ms.
- For 30 minutes, 20 recalls and 5 captures per second from 16 clients: recall p95 of one scope is at most 100 ms and
  of seven scopes at most 250 ms, p99 of both together at most 1.2 s, and capture p95 at most 20 ms.
- For five more minutes at twice that rate, p99 of recalls is at most 1.2 s.
- An event can be found at most 5 s after its capture was due, at p95 of each load.
- No request fails, and none returns anything from outside its scopes. After the server is killed, every
  acknowledged event is there, and each that is looked for by its own word is found exactly once.
- After each of five cold starts, a recall has found something within 60 s. "Cold" means that the files of the store
  are not in the cache of the system.
- The server's peak memory stays at most 2,048 MiB, an eighth of the machine's.
- Report the disk space per event before and after, the CPU time during the load, and p50, p95 and p99.
- Measured as V03b requires.

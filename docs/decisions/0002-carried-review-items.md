# 0002: Requirements carried into later phases

Status: accepted. Each item must appear in its phase's cases before coding.

## Phase 3: limits before the server is opened to a network
In phase 1 the server listens only on the local machine by default. A client
with valid access that reads replies slowly can still make it hold many large
replies in memory. Before the phase 3 container listens on a network, limit open
connections, the memory held by unsent replies and the time a reply may take to
send. Test that slow readers stay within the limit and do not block others.

## Phase 3: index rebuild under change
Public corrections and deletion do not exist yet. Exercise updates and removals
through internal storage fixtures first, then repeat the same cases through the
public API in phase 5 (corrections) and phase 6 (deletion).

## Phase 7: freshness mark
- The off-host mark advances only by a conditional write from the exact
  previous sequence and hash. A delayed retry can never replace a newer mark.
- Order is local commit, ledger entry, mark, then completion. Test a crash at
  each boundary, especially after the ledger entry and before the mark.
- A ledger ahead of its mark is resolved by verifying the hash chain and
  advancing the mark conditionally. A ledger behind its mark stays isolated.

## Phase 7: pending changes and volume loss
If the off-host store is down, deletions and permission changes apply locally
and are reported as pending. If the local volume is then lost, those pending
changes are lost too, and a restore can neither reapply nor detect them. The
API and runbook must say so, expose the pending count and age, and tell
operators to reissue unconfirmed changes before enabling reads.

## Rejected in phase 1

- **An empty, higher-numbered log can hide a deleted live log at startup.** An
  empty newer log is also the normal state after a start without writes, once
  RocksDB has flushed the older log and removed it. RocksDB tracks the logs it
  closes, so the harmful case needs someone to delete the live log and plant the
  empty file. Decision 0001 leaves forged files out of scope.
- **Deleting an older log while the server runs does not stop retries.** After
  RocksDB moves to a new log it may still need older ones, and telling expected
  removal from loss would mean duplicating its bookkeeping. Nothing is lost
  silently: RocksDB tracks closed logs and refuses the next start, which a
  regression test proves.
- **Published evidence ignores changes that were made and then reverted.** After
  a squash merge the tested commit is gone, so the evidence is matched by input
  digest. A matching digest means every input is byte-identical to what was
  tested, so the result still applies. Intermediate commits are checked for new
  evidence, before it is published.
- **V03a-11 only injects a failure before the database write.** That is one of
  two tests for the case. `v03a_11_a_real_write_failure_is_not_acknowledged_and_stops_writes`
  limits the server's file size, so RocksDB's own write fails partway, and then
  checks the reply, the refusal of later writes and the reopened record counts.
- **Readiness can report success for up to a second after the live log is
  lost.** Each probe writes and syncs, so its success is reused for one second
  to keep unauthenticated callers from causing load. Any readiness answer is
  that old by the time it is used. Safety does not depend on it: every capture
  and retry checks the live log itself before it is acknowledged.
- **After a squash merge, the baseline may name an older of several runs of the
  same inputs.** Equal input digests mean byte-identical source, lock file and
  toolchain, and the baseline server is rebuilt and measured again in the same
  session. Whichever commit is named, the comparison is the same.

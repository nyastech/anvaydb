# 0002: Requirements carried into later phases

Status: accepted. Each item must appear in its phase's cases before coding.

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

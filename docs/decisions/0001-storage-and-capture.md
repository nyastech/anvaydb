# 0001: RocksDB authority and the capture contract

Status: accepted for phase 1

One process owns an embedded RocksDB store, which is the source of truth. All
conditional writes pass through one coordinator. A capture writes the event,
idempotency receipt, processing job, index change, sequence and lookup entries
in one batch with the WAL enabled and synced. The API acknowledges only after
that batch commits. Search indexes are derived and can be rebuilt.

Startup fails if the WAL is damaged anywhere except a torn final record, which
was never acknowledged. RocksDB does not track the live WAL's length, so a live
WAL cut cleanly between records, or a damaged last record, cannot be told apart
from an ordinary crash. Verified backups in phase 7 cover that case.

Consequences: a second writer process is unsupported, sync latency bounds
capture latency, and concurrent retries are resolved by the coordinator.

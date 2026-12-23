# 0001: RocksDB authority and the capture contract

Status: accepted for phase 1

One process owns an embedded RocksDB store, which is the source of truth. All
conditional writes pass through one coordinator. A capture writes the event,
idempotency receipt, processing job, index change, sequence and lookup entries
in one batch with the WAL enabled and synced. The API acknowledges only after
that batch commits. Search indexes are derived and can be rebuilt.

Consequences: a second writer process is unsupported, sync latency bounds
capture latency, and concurrent retries are resolved by the coordinator.

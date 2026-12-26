# 0001: RocksDB authority and the capture contract

Status: accepted for phase 1

One process owns an embedded RocksDB store, which is the source of truth. All
conditional writes pass through one coordinator. A capture writes the event,
idempotency receipt, processing job, index change, sequence and lookup entries
in one batch with the WAL enabled and synced. The API acknowledges only after
that batch commits. Search indexes are derived and can be rebuilt.

An idempotency key is unique within a tenant and scope, whoever sends it. A
retry by the same actor replays the original event. Another actor using the key
gets a 409 without the event's ID: replaying would report success for an event
that actor never sent. Actors sharing a scope should therefore put something of
their own in their keys.

Before RocksDB replays the WAL, startup reads it and refuses to continue if any
valid record follows an invalid one, in the same log file or a later one.
RocksDB alone would treat a damaged length field as a torn final write and drop
every later event.

RocksDB also does not notice if the log it was writing to disappears. `FORMAT`
therefore names the newest log that holds an acknowledged write, updated before
the first acknowledgement from each new log. Startup fails if that log is gone
and no newer one has replaced it. If it disappears or is replaced while the
server runs, the next write or retry is not acknowledged and writes stop.

These checks catch lost and damaged files, not forgery. Anyone who can write
plausible files into the data directory can change the store, so access to it
must be restricted. New folders, including `db`, are created for the server's
user only. The permissions of a data directory that already exists are kept.

Two cases still look like an ordinary crash: a WAL cut cleanly between records or
in the few bytes that start one, and damage to only the last record. Verified backups in phase 7 cover them.

Consequences: a second writer process is unsupported, sync latency bounds
capture latency, and concurrent retries are resolved by the coordinator.

# 0014: Upgrades and full disks

Status: accepted. Tested by V11.

## Upgrades
- A newer server opens the store of an older one, and adds what is missing at that start. It can be stopped
  or killed at any moment. The next start goes on.
- `FORMAT` has the version of what is stored. A server that does not know it changes nothing, and names both
  versions. The same goes for the manifest of a checkpoint.
- Phase 1 had format 1. Nothing was released with it, so nothing reads it.
- There is no way back to an older server, except to restore a checkpoint from before with it. **Make one
  before each upgrade.**
- The tests open stores that the server of each merged phase really wrote, not ones that are made to
  look so. `scripts/verify/old_stores.py` makes them. Each phase that changes what is stored adds one.
- An upgrade gives nobody more access than before. So a demo store from before erasures cannot erase.

## Full disks
- A server that cannot store an event refuses it, and `/v1/admin/ready` says that it is not ready. Whatever it
  confirmed is there. **Make room, and then start it again.**
- An upgrade without room fails, and ends at the next start with room.
- Without room for a checkpoint or the ledger, the server goes on. It tries a checkpoint again after 5
  minutes. An erasure stays at `recording` until the ledger has it.
- A restore without room fails, and no server opens what is there. Run it again once there is room.
- RocksDB reserves about 70 MiB for its log besides what is stored. So does each restored store.

## Limits
- A restore that is killed in its first moment, before it has marked the folder as its own, leaves one that is as
  good as empty. A server that is started there makes a new store.
- The tests use small disks in memory that are really full. They do not show how a disk behaves that fails in
  other ways, such as one that hangs.
- The measured restore copies between folders of one machine. With S3, the time to copy comes on top.

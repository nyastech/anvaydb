# V11: faults during backups, restores and upgrades

| Case | Action | Required outcome |
|---|---|---|
| V11-00 | Lose a store of pilot size five times after erasures, and restore it each time | The time until search finds everything, the age of the checkpoint, the most disk that was needed, and the records, all within the limits |
| V11-01 | Cut off the copy of a checkpoint, and of a restore | Neither is offered or opened; the original store goes on; the next try ends |
| V11-02 | Change a byte of a checkpoint, or cut a file short | The restore refuses; the original store, the checkpoint and the ledger are unchanged; an older checkpoint can be restored |
| V11-03 | Open a store, and restore a checkpoint, that a newer version made | Refused, and the message names the versions; no file changes |
| V11-04 | Open stores that the servers of phases 1 to 6 made | Either everything is there and goes on, also after a backup and a restore, or it is refused without a change |
| V11-05 | Stop such an upgrade at each write, also by a crash | The next start ends it with the same result |
| V11-06 | Fill the disk of a server while it captures | What is not stored is refused; the server says that it is not ready; what it confirmed is there after a restart with room |
| V11-07 | Fill the disk during an upgrade | The start fails; with room, the next one ends with all that was there |
| V11-08 | Fill the disk of the checkpoints, and then of the ledger, during a backup | No checkpoint is offered that is not whole; the server goes on; the next one ends once there is room |
| V11-09 | Fill the new disk during a restore | It stays isolated; with room, the same command ends it |
| V11-10 | Lose the volume of a container, restore to another one, and repeat the lookup and the search | The same event with its ID, text and time, once the index is built again |

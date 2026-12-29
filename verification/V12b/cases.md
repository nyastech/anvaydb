# V12b: the life of a server on a machine of its own

| Case | Action | Required outcome |
|---|---|---|
| V12b-01 | Start while the disk for the data is not mounted | Nothing starts, and no empty store is made in its place |
| V12b-02 | Start without the settings, or without naming an image | Refused, and the message says what is missing |
| V12b-03 | Start for the first time | Nobody has access |
| V12b-04 | Stop and start while a client stores events | The server ends by itself with 0; every confirmed event is there |
| V12b-05 | Back up, move the data to another disk, and give the server more or less memory | The same |
| V12b-06 | Replace the token | The new one works before the old one is withdrawn; then the old one is refused |
| V12b-07 | Go back to the published release, and store more | The same as V12b-04 |
| V12b-08 | Go forward again | What was stored before and in between is there |
| V12b-09 | Start a second server on the same disk while the first runs | The second is refused, and the first goes on |
| V12b-10 | Export, and import on another host | Every event, fact, correction and search result is the same |
| V12b-11 | Use the old token on the other host | Refused, since tokens are not exported |
| V12b-12 | Repeat V12b-04 to V12b-11 and V12b-15 five times | The same each time |
| V12b-13 | Lose the disk after a backup, and restore to a new one | Every event and the history of the fact are there, and the token works |
| V12b-14 | Go back with the published release and the checkpoint from before, although there is a newer one | Everything from before is there, and what was stored after is not |
| V12b-15 | Send confirmed events again after each change, to the other host after an import, and after each restore | The same event comes back, and nothing is stored twice |

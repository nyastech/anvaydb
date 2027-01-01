# V12d: backups of a hosted server

A service that runs AnvayDB for others has keys for its buckets that end after an hour. It makes a checkpoint before it
changes something, while the server runs, and has to see whether backups work. After a restart it must not serve an old copy.

| Case | Action | Required outcome |
|---|---|---|
| V12d-01 | Give each place a file with keys of its own | All three are used, each only with its own keys |
| V12d-02 | Change the keys 100 times while the old ones end at once, and once in the middle of a checkpoint | Every change is stored outside without a restart, and no request is sent with the old ones |
| V12d-03 | Start without the file, and with one that is empty, cut short or something else; break it later | The server goes on. It uses the last good keys, or none, and takes the right ones once they are there |
| V12d-04 | Give a place keys in a file and in the environment, or a file without a region | Refused, before a store is made |
| V12d-05 | Let the service repeat the keys in its errors, and put a key where it does not belong in the file | No key is in the log, an error or the state |
| V12d-06 | `backup` while the server runs, then lose the disk | The checkpoint has all that was confirmed before the command; the server went on meanwhile |
| V12d-07 | Ask for one while another is under way, and from several sides at once | What was confirmed before each command is in the checkpoint that it names; those that wait together share one |
| V12d-08 | Ask while the place for checkpoints is gone, and again once it is back | The first fails with the reason, and the server goes on; the second succeeds at once |
| V12d-09 | `backup-state` with changes pending, after a failure, without a checkpoint, without backups and without a server | It tells the age of the newest checkpoint, what is pending and since when, and the last failures; otherwise it says what is missing |
| V12d-10 | Start with `--wait-for-mark` while the mark cannot be reached | No client can connect, no access changes, and `backup-state` says why; it serves once the mark is there |
| V12d-11 | The same on an old copy of the disk, after another one has taken over | It ends with an error and never serves |
| V12d-12 | Stop it while it waits | It ends by itself with 0 |
| V12d-13 | Use an address that is taken | Refused before a store is made, also with `--wait-for-mark` |
| V12d-14 | Stop the command, or the server, while a checkpoint is made | Without the command it is completed; without the server the command fails |

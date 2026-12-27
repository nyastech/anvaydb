# V10b: erasures and access after a restore

A checkpoint is made. Then Asha's review is erased, and the access of an agent is
withdrawn. Then the disk is lost.

| Case | Action | Required outcome |
|---|---|---|
| V10b-00 | Make 200 seeded histories of captures, facts, erasures, grants, credentials and checkpoints, and restore each from a checkpoint | Every answer equals that of an independent model; no erased event and no withdrawn access returns |
| V10b-01 | Restore a checkpoint from before the erasure, and look for the event by ID, search, facts, beliefs and episodes | It is nowhere, before and after the purge, and in no file afterwards |
| V10b-02 | Use the withdrawn grant and the withdrawn credential on the restored store | Refused; what was granted since works |
| V10b-03 | Restore with a ledger that is correct but older than the mark | Isolated; no server opens it |
| V10b-04 | Restore while the mark cannot be reached, or is missing | Refused before anything is copied, or isolated if it was there until then; run again once it is there, it continues and ends |
| V10b-05 | Remove, change, swap or add an entry of the ledger; restore with the ledger of another store | Isolated |
| V10b-06 | Give a ledger that is ahead of its mark, also with changes from a server that no mark knows or from a copy of the same disk | Isolated, with the number of changes after the mark and the names of all others; the server that wrote them advances the mark, or a restore that is told to accept this: it applies those that follow the mark, and leaves out the others |
| V10b-07 | Restore a checkpoint that already has every change | Ends at once; nothing is applied twice |
| V10b-08 | Stop the server at each write of a change, of the ledger and of the mark | At the next start all is published once; no change is lost or skipped |
| V10b-09 | Make the ledger, then the mark, unreachable, and erase and revoke; start without the three places and erase | Both take effect at once and are pending; the erasure is not complete; both are stored once the place is back. Without the places, no erasure completes until the backups are given up |
| V10b-10 | Send a late retry of an old mark | Refused; the newer one stays |
| V10b-11 | Start the old server again after a restore; start a server on an old copy of its disk | It stops and serves nothing more |
| V10b-12 | Change a byte of a copied file, remove one, or cut one short | No restore; the folder stays isolated |
| V10b-13 | Stop a backup at each step | No manifest, so it is not offered; the next one succeeds and clears the rest |
| V10b-14 | Restore into a folder that is not empty | Refused; nothing in it changes |
| V10b-15 | Stop a restore at each write | Isolated; run again, it ends with the same result |
| V10b-16 | Open a store of an earlier version, then change access, back up and restore | Its ledger starts there, and the restore has all |
| V10b-17 | Give places that are the same, inside each other or inside the data directory, or a backup without a ledger | Refused before the store is touched; no key is shown |
| V10b-18 | Keep the newest 2 of 4 checkpoints | Two are left, and both can be restored |
| V10b-19 | Capture, recall and erase while a checkpoint is made | All go on; the checkpoint is consistent |
| V10b-20 | Run the tests that use the three places again with an S3 stand-in, with 50 of the histories. Not again: what is about folders or settings, and the tests that start the server | Same results; each place gets only its own credentials |
| V10b-21 | Change a checkpoint together with its manifest, so that they agree | Refused before anything is copied |
| V10b-22 | Erase the last review behind a policy of another scope, and store the ledger in parts | The erasure is not reported as complete before that of the policy is stored too |

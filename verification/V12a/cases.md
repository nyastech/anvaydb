# V12a: export and import

What the timed export and import have to show is in `acceptance.md`.

| Case | Action | Required outcome |
|---|---|---|
| V12a-01 | Export a store with all that it can have | The files have every event with its ID, times, scope and actor, every version of every fact, the beliefs, policies and grants, and the names of the embedding models; the manifest has the number and the checksum of each |
| V12a-02 | Import it, and ask both stores the same | The same answers about events, facts at every moment, beliefs, episodes, policies and erasures; a repeated request with a known key is recognized |
| V12a-03 | Export while an erasure has only hidden its events, and after it has ended | No file has their contents or what rested only on them; nothing brings them back after the import, also not a repeated request |
| V12a-04 | Change, cut short, remove or add a file of the export | Refused; no server opens the folder; the export and the source stay as they were |
| V12a-05 | Import what a newer version made | Refused, and the message names both versions |
| V12a-06 | Stop an import at each write, also by a crash | No server opens the folder; the same command ends it with the same result |
| V12a-07 | Stop an export, or fill its disk | What is there cannot be imported; the store is unchanged, and the next export ends |
| V12a-08 | Import with other names for some identities | Every record has the new name; each reviewer still counts once; two that would become one, one that would become another kind, and one that the export does not have are refused |
| V12a-09 | Import to a folder in use, and export a store in use | Both refused, and nothing changes |
| V12a-10 | Look for credentials in an export, and use the old token after the import | No token and no hash of one is there; the old token is refused; each grant is as it was, also those withdrawn or expired |
| V12a-11 | Export a store with a damaged or missing record | Refused, instead of leaving it out |
| V12a-12 | Export, import and search with the released program, without a network | The new server finds the same once its index is built |
| V12a-13 | Go on with an imported store: capture, correct, review, erase, back up and restore, and export it again | All work as in the source; without a change between, the second export has the same files |

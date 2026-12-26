# V10a: erasing events and what rests on them

An erasure is acknowledged once its events are hidden. Their contents are then
purged in the background, and the erasure is complete once no file has them.

| Case | Action | Required outcome |
|---|---|---|
| V10a-01 | Erase events, then look up, recall by words and by meaning, ask for status and cite them | None is found by any request sent after the acknowledgement |
| V10a-02 | Erase the only source of a fact, then ask about now and the past, and recall it by name and value | Neither the value nor its reason is returned, before and after the purge |
| V10a-03 | Erase one of two sources of a fact | The fact stays, and no longer names the erased event |
| V10a-04 | Erase the source of a correction | The corrected value is gone. The one before it still answers for its own known time, and is not brought back for later |
| V10a-05 | Erase the source of an unverified fact, and all facts of a claim | Verified facts and revisions are unaffected; a claim with nothing left loses its names too |
| V10a-06 | Record and correct a claim while its erased values are not purged yet | Erased values cause no conflict; a correction based on what was erased is refused |
| V10a-07 | Repeat a capture and a fact change with their keys after the erasure | 409 `ERASED`; nothing is stored again |
| V10a-08 | Erase an event while a worker processes it, and while it waits or has failed | The job is gone; the late result changes nothing |
| V10a-09 | Erase an event while its text is with the embedding provider, and vectors of an unused model | No vector of it remains |
| V10a-10 | Erase events while the index is rebuilt, and crash before and after its commit | The index equals a rebuild and has none of them |
| V10a-11 | Kill the server at every write of an erasure and its purge | An acknowledged erasure stays hidden at every moment and completes after a restart |
| V10a-12 | Search all files of the data directory for erased text, vectors and names, after completion | They are in no file, also not in logs of the database |
| V10a-13 | Capture, correct and recall while files are rewritten | All succeed; nothing else is lost, also after a kill |
| V10a-14 | Erase without the permission, in another scope and as another tenant; ask for the erasure | 403 or 404, without saying what exists |
| V10a-15 | Erase known, unknown and foreign events together, and repeat the request | Known ones are erased once; the others are listed alike as not found; the repeat names the same erasure |
| V10a-16 | Send no events, too many, repeated ones and unknown fields | 400, or each counts once; nothing else changes |
| V10a-17 | Read the ledger of an erasure | It has IDs, scope, actor, times and its control sequence, and no content |
| V10a-18 | Open a store made by phase 5 that has facts with sources, then erase one | Its facts are found and purged like new ones |
| V10a-19 | Damage a record that a purge needs | Its erasure does not complete and stays hidden; others complete |
| V10a-20 | Erase and wait through the Python SDK | Results, progress and `ERASED` are typed |
| V10a-21 | Apply 5,000 seeded captures, fact changes and erasures | Every answer equals that of an independent model, before and after the purge |

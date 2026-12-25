# V05a: the text index

"Matches a rebuild" means that the live IDs, revisions and content equal those
of an index newly built from the same store. No public call can update or remove
an event yet, so those changes come from storage fixtures (decision 0002).

| Case | Action | Required outcome |
|---|---|---|
| V05a-01 | Search exact IDs, domains, punctuation, and English and Hindi text | Each finds its event; query syntax in the text has no special meaning |
| V05a-02 | Replace an event's content, then remove another event | Only the new content is found; the removed event never is |
| V05a-03 | Crash before the index commit, after it, and before the live name changes | After restart the index matches a rebuild; one result per event |
| V05a-04 | Delete the index, damage each kind of index file, and use another format or store ID | Each is noticed at startup or on first read, and recovers to match a rebuild |
| V05a-05 | Recall while no complete generation exists | 503 `INDEX_REBUILDING`; never an empty success; captures still work |
| V05a-06 | Insert, replace and remove while a rebuild runs | The switched index matches a rebuild; nothing is lost, doubled or brought back |
| V05a-07 | Recall continuously through a rebuild and its switch | Every answer comes from one complete generation |
| V05a-08 | Crash during a rebuild, then restart | Its remains are not used; they are removed only if this store made them |
| V05a-09 | Apply 1,000 seeded random changes with restarts at random points | The index matches a rebuild after each restart |
| V05a-10 | Fill the disk, or make the index folder read-only | Captures still work; recall answers or reports the state; it recovers once there is space |
| V05a-11 | One tenant has a large indexing backlog and another has one event | The small tenant's event is indexed without waiting for the backlog |
| V05a-12 | Search for another English form of a word, for its exact form, and for Hindi words | Both English forms are found, the exact one first; Hindi matches as written |

# V07: facts, corrections and time

Times are UTC. The budget example: ₹5 lakh is recorded as valid from January 1.
On February 10 it is corrected to ₹8 lakh from February 1.

| Case | Action | Required outcome |
|---|---|---|
| V07-00 | Make 10,000 seeded changes and ask at both sides of every edge | Every decision and answer equals the oracle's |
| V07-01 | Ask for February 5, known on February 6 | ₹5 lakh |
| V07-02 | Ask for February 5, known on February 11 | ₹8 lakh |
| V07-03 | Ask for January 20, known on February 11 | ₹5 lakh |
| V07-04 | Ask one microsecond before, at, and after each edge of valid and recorded time | A start belongs to its interval, an end does not |
| V07-05 | Record a value for a span in the past, before all others and between two | It answers for that span only; other spans keep their answers |
| V07-06 | Send corrections of one claim at the same moment, based on one revision | Exactly one succeeds; the others get a conflict and change nothing |
| V07-07 | Record another verified value over an existing one without correcting it | 409; the claim is unchanged |
| V07-08 | Correct, withdraw and correct again, then ask as known before each step | Every earlier answer is preserved |
| V07-09 | Overlap values of a claim with many values, and correct one of them | All others stay; the same value never overlaps itself |
| V07-10 | Record competing unverified values, also hundreds, and recall them | They are returned apart and marked, and change no verified answer, limit, revision or cardinality |
| V07-11 | Set the clock back between two corrections | Recorded times still rise; both corrections can be asked about |
| V07-12 | Repeat a request with its key, also after a restart; then change it | One change; the same reply; a changed payload gets 409 |
| V07-13 | Kill the server around the commit of a correction | After restart, all of it or nothing exists, and a confirmed one always does |
| V07-14 | Use events of another scope or tenant, or unknown ones, as sources | Refused alike, without saying which exist |
| V07-15 | Ask, record and correct without the permission, in another scope and as another tenant | 403, whether or not the claim exists |
| V07-16 | Send empty, reversed and out-of-range spans, too large values and unknown fields | 400; nothing is stored |
| V07-17 | Search for a fact by its old and new value after a correction through the public API | Only the current value is returned; the index matches a rebuild |
| V07-18 | Correct facts while the index is rebuilt, and crash before and after its commit | The index matches a rebuild; no value is lost, doubled or brought back (decision 0002) |
| V07-19 | Compare event recall before and after adding facts with the same words | The same events in the same order |
| V07-20 | Record, correct and ask through the Python SDK | Values, times and conflicts are typed and can be told apart |
| V07-21 | Open a store made by phase 4 | Its events, vectors and index still work; facts can be added |

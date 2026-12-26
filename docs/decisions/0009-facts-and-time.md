# 0009: Facts, corrections and time

Status: accepted for phase 5.

## Facts are not events
- An event is evidence and never changes. A fact is a statement that can turn out
  to be wrong: a subject, a predicate, optional qualifiers and a value.
- Subject, predicate and qualifiers together are the **claim**. Within one scope,
  a claim has one ID, computed from them. All its versions are stored under it.
- A version names the events it rests on, who recorded it and why. Those events
  must exist in the same scope, and the caller must be allowed to look them up.

## Two times
- **Valid time** says when a value held in the world. The caller gives it.
- **Recorded time** says when this store knew it. Only the server sets it.
- Without a known time, a question uses all that is stored, even if the clock was
  set back since.
- Both are half-open intervals in UTC. An open end means "until further notice".
- Recorded time rises with every change of a claim, even if the clock is set back.
  A change is then recorded one microsecond after the one before it.
- A question names a moment in each: valid at, known at. Both default to now.

## Corrections
- A correction gives a value for a span of valid time. Versions it overlaps are
  closed in recorded time, never deleted. Their parts outside the span are stored
  again as new versions with the same value, sources and author. A question about
  an earlier known time therefore still gets the old answer.
- A correction without a value withdraws the claim for that span.
- A version that is closed keeps who closed it, from which events and why.
- Recording a different value over an existing one is refused with a conflict.
  Replacing it takes a correction, so that it cannot happen by accident.
- The new value holds for the whole span, also where nothing was known before.
- A correction names the revision of the claim it was based on. If the claim has
  changed since, it is refused. Of two simultaneous corrections one succeeds, and
  the other caller sees the new state and decides again.
- Requests can carry an idempotency key, as captures do.

## One value or many
- By default a claim has at most one verified value at any moment. It can also have
  many, such as the members of a team. The first verified value decides that.
- A claim can have at most 200 verified versions that are known at once, since each
  change reads them all. Closed versions have no limit.
- Whole numbers are one value however they are written, so 5.0 is 5. They are
  compared by their digits. A client that sends 2^60 once as an integer and once as
  a rounded float has sent two values.
- With many values, each has its own intervals. A correction names the value that
  it replaces.
- **Unverified** statements are kept apart, also in the text of a recalled fact.
  They close no verified version, and leave the claim's revision, its number of
  values and its limit as they are. This phase does not promote them.
- Only the newest 50 of a claim are known. A further one closes the oldest, and one
  that repeats an earlier one of the same author closes that. Both can still be
  asked about as known then.

## Access
- `Assert` allows unverified facts, and `Decide` verified facts and corrections.
  Asking takes `Recall`. All are for exactly one scope, as before.
- A denied caller cannot tell whether a claim exists.
  One who may decide, but not recall, learns from refusals which revision and
  number of values a claim has, and can test whether a value is there. Give
  `Decide` only to those who may know the facts of the scope.

## Search
- A claim is one document in the text index: subject, predicate, qualifiers and
  the values known now. It is replaced through the same change log as events, and
  counts as part of a separate space, so events rank exactly as before.
- Recall returns facts that are valid and known now in the `facts` layer. The
  store decides that, not the index. Facts get no vectors in this phase.
- Facts may use up to half of a recall's text budget, and come before events in
  it. They are never cut, since a part of a value would be another value. One that
  does not fit is left out. After ten claims with a verified value too large for the
  space that verified values leave, the search ends, to limit its time. A smaller
  fact further down can then be missing, and `more_facts` is true.
- Verified values of a claim come first, then at most two unverified ones. Claims
  are in order of relevance, so guesses about other claims can still come before a
  verified fact.
- The index also has values that do not hold now. If too few of the first
  candidates do, up to 1,000 are read. A recall says whether facts that match may
  have been left out.
- If only unverified values of a claim have changed since the index saw it, its
  verified ones are still returned. The recall is then not up to date.
- Very many large unverified statements can use up what one recall may read. It
  then says that facts may be missing.

## Storage
- Facts are in a new column family, `knowledge`. Opening a store with this version
  adds it, and older servers can no longer open the store.
- Closed versions are in an interval tree over recorded time, so that a question
  about an early time reads only what was known then. Each is stored twice, once
  under the start of its time and once under its end.
- A new version takes the place of a closed one, so that a claim which changes often
  stays as fast to read as others.
- One question reads a bounded number of records. It then says that there may be
  more. A claim that is named completely is read first, so it is always found.
- A damaged claim is left out of an answer, which says so. In the index it keeps the
  names and values that can still be read. A recall for only what was lost cannot
  find it, and does not say so. If the record of its scope and names is lost, no
  recall can find it once the index has been rebuilt; only the server's log tells.
- A correction, its receipt and its index change are one synced batch.

## Not in this phase
Extraction of facts from events, promotion, and erasure of facts whose events are
deleted. They belong to phase 6.

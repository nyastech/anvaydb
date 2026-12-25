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
- Recording a different value over an existing one is refused with a conflict.
  Replacing it takes a correction, so that it cannot happen by accident.
- The new value holds for the whole span, also where nothing was known before.
- A correction names the revision of the claim it was based on. If the claim has
  changed since, it is refused. Of two simultaneous corrections one succeeds, and
  the other caller sees the new state and decides again.
- Requests can carry an idempotency key, as captures do.

## One value or many
- By default a claim has at most one verified value at any moment. A claim can be
  created as having many, such as the members of a team. That is then fixed.
- A claim can have at most 200 versions that are known at once, since each change
  reads them all. Closed versions have no limit.
- With many values, each has its own intervals. A correction names the value that
  it replaces.
- **Unverified** statements are kept apart. They compete with nothing, close
  nothing and are always marked. This phase does not promote them.

## Access
- `Assert` allows unverified facts, and `Decide` verified facts and corrections.
  Asking takes `Recall`. All are for exactly one scope, as before.
- A denied caller cannot tell whether a claim exists.

## Search
- A claim is one document in the text index: subject, predicate, qualifiers and
  the values known now. It is replaced through the same change log as events, and
  counts as part of a separate space, so events rank exactly as before.
- Recall returns facts that are valid and known now in the `facts` layer. The
  store decides that, not the index. Facts get no vectors in this phase.
- Facts may use up to half of a recall's text budget, and come before events in
  it. They are never cut, since a part of a value would be another value. One that
  does not fit is left out.

## Storage
- Facts are in a new column family, `knowledge`. Opening a store with this version
  adds it, and older servers can no longer open the store.
- A correction, its receipt and its index change are one synced batch.

## Not in this phase
Extraction of facts from events, promotion, and erasure of facts whose events are
deleted. They belong to phase 6.

# V06a: embeddings and exact search

The provider is a test server on the same machine, with synthetic vectors.

| Case | Action | Required outcome |
|---|---|---|
| V06a-01 | The provider returns a wrong dimension, zero length, infinity, NaN, too few or too many vectors | Nothing is stored; it is counted as a failure and tried again |
| V06a-02 | Search with ties, one event, no event, and limits of 0 and the maximum | Equals an independent search over all vectors; ties go to the highest ID |
| V06a-03 | Put close vectors in another tenant, a similar scope and another generation | None is returned, and the results do not change |
| V06a-04 | Change the model, then its version, then its dimension, while events arrive | No search mixes generations; the old one goes only after the new one has caught up |
| V06a-05 | Replace an event, then remove another, before and after they are embedded | Only the new content is found; no vector of the removed one remains |
| V06a-06 | Kill the server at random moments while it embeds | Afterwards every event has exactly one vector, equal to a fresh build |
| V06a-07 | The provider is down, slow, or returns 429 and 500 | Captures and text recall go on; the backlog drains once it recovers |
| V06a-08 | The provider refuses one event of a batch | The others are embedded; that one is reported as skipped |
| V06a-09 | The provider refuses the key | No event is skipped; it recovers with a valid key |
| V06a-10 | Start with a plain HTTP address on another machine, a missing model, or a bad dimension | It refuses to start with a clear message that does not contain the key |
| V06a-11 | One tenant has a large backlog and another has one event | The small tenant's event does not wait for the backlog |
| V06a-12 | Start without a provider, on a new store and on one that has vectors | Recall is text search only; nothing is sent anywhere |
| V06a-13 | An event changes while its text is at the provider | The late vector is not stored |

# V09b: hybrid and batch recall

| Case | Action | Required outcome |
|---|---|---|
| V09b-01 | Merge two rankings that share some events | Order equals the sum of 1/(60 + rank), then the highest ID; each event once |
| V09b-02 | Recall with another word for the same thing, and by an exact ID | Both are found |
| V09b-03 | The provider is down, or slower than its time limit | The answer equals text search, in time, with `semantic` as `unavailable` |
| V09b-04 | Recall while events wait for vectors, and after | `partial`, then `ok`; new events are found by their words at once |
| V09b-05 | Batch of an own scope and six peers | One entry per scope, in the order asked, each equal to a single recall with its share of the text budget |
| V09b-06 | Batches with 0, 1, 7 and 8 scopes, repeated ones, and too many events | The limits work; anything beyond them is a 400 |
| V09b-07 | A batch with a configured provider | The query is embedded exactly once |
| V09b-08 | A text budget smaller than the results of a batch | Each scope keeps to its share; cut text is marked; every result keeps its ID and source |
| V09b-09 | One tenant's batches use every place for recalls | Memory stays within its limit; captures go on; others wait at most 5 s |
| V09b-10 | Single and batch recall through the Python SDK | Denied entries, missing vectors and errors can be told apart |
| V09b-11 | Repeat the frozen queries by text search alone | The same results as frozen |

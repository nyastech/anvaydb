# V06b: faster search among many vectors

The plan names an HNSW graph for this. It is measured here, but the server uses small copies of the vectors in memory,
which miss nothing. Decision 0016 has the reasons.

| Case | Action | Required outcome |
|---|---|---|
| V06b-01 | Add, replace, skip and remove vectors after the copy was made, then search in every way | Every result equals that of comparing with all vectors, in every bit |
| V06b-02 | Search from several threads while vectors change | No search misses a vector that was there all the time; a stored one is found at once, and a removed one never |
| V06b-03 | Give the copies less memory than they need, and drop a set of vectors | They stay within their memory, one that is in use does not make room for a new one, and they go with what they copy |
| V06b-04 | Let a write fail before and after it reaches the disk | No copy is left, and searches find what the store has |
| V06b-05 | Search a scope while a write to it is under way, for the first time and with a copy | The result is what the store has at that moment, and the write is not lost to later searches |

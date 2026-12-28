# 0016: Faster exact search among many vectors

Status: accepted for phase 8. It replaces the HNSW graph that was planned.

## The problem
A search compares its query with every vector of one scope, and reads all of them from the disk or its cache. That
takes about 40 ms for 15,000 vectors of 1,536 dimensions, and grows with their number.

## What the server does
- For each large scope it keeps a **copy in memory**, with one byte for each number instead of four. What it copies is
  the difference `d` of a vector and the center `m` of the scope, which is the average of its first 256. Texts of one
  scope are often alike, and then the differences are small and their copies more exact. It notes how far each is off.
- That gives an upper bound for the similarity of the query and the real vector. For a query `q` of length 1, its rounded
  form `r`, a vector `m + d` and the copy `c` of `d`: `q·(m + d) = q·m + r·c + (q - r)·c + q·(d - c)`, which is at most
  `q·m + r·c + |q - r| |c| + |d - c|`. A small margin covers the rounding of floating-point sums.
- The search reads the real vectors from the store, the highest bound first. It ends once no bound left can reach
  the worst result so far. **So the result is exactly that of comparing with all vectors.**
- If that would take more than an eighth of the vectors, or more than 1,024, it compares with all of them instead.

## Why not HNSW
- The plan allows HNSW where it finds at least 95% of the ten nearest and is faster. It finds fewer the more
  vectors there are, and to find more it has to look at more. The record of V06b has the numbers.
- The copies miss nothing, so there is no quality to measure for each workload, and no setting to get wrong.
- They are made in the time of a few searches. A graph of 100,000 vectors takes minutes, and also after every start
  unless it is stored too. A stored graph would be one more file that keeps something of erased events.
- Removing a vector from a copy is exact. From a graph it leaves holes, or needs parts of it to be built again.
- **HNSW is faster in scopes with more than about 30,000 vectors.** With 100,000 it saved some 15 to 20 ms in trials,
  but found only 94% of the ten nearest. A provider usually takes longer than that to embed the query. The vectors
  were synthetic, and a graph may find more with those of a real model. If scopes with many hundred thousand vectors
  become common, this should be decided again.

## How the copies stay right
- The store changes them in the same place where it writes, just before each write. If a write fails, all of them
  are dropped.
- Until the write has ended, a search does not rely on the copy for the events that it changes. It reads from the
  store what that has of them.
- A search takes the copy and a snapshot of the store at the same moment, and reads only from these. So its result is
  that of one moment, whatever is written meanwhile. If a vector does not have the change number that was noted with
  its copy, something is wrong, and the search compares with all vectors.
- Making a copy takes two passes: a search first counts the vectors, and then reads them again. Changes meanwhile are
  noted, and made at the end. No copy is begun while a write to its scope is under way, since that write might be neither
  read nor noted.
- A search works on the state that it began with. A change copies the 128 vectors around it if a search still uses
  them, so neither waits for the other to end. They only share a lock for the
  moment in which a change is made or a search begins.
- They are never written to a file. A removed vector leaves the copy at once. An erased one too, since it is
  removed the same way. Only its share in the center, an average of 256 vectors, stays until the copy goes.

## Memory
- `--vector-memory-mib` limits all copies together, to 256 MiB unless the operator says otherwise. That is enough for
  about 160,000 vectors of 1,536 dimensions. 0 turns them off.
- Only scopes with at least 1,000 vectors get one. The one that was not used for the longest time makes room for a new
  one, but none that was used within a minute. A scope that does not fit is searched without.
- A copy that shrinks to less than half of that goes too.
- If copies grow beyond the limit, the one that was not used for the longest time goes at once.
- A copy that is gone still counts while a search uses it, so no new one is begun in its place. **Copies that grow at
  that moment can exceed the limit until the search ends.** So can the 128 vectors around a change that a search still
  uses.
- Room is made before a copy is, and only one is made at a time. Vectors that change meanwhile count too,
  and if they do not fit, there is no copy yet.

## Limits
- If nearly all texts of a scope are almost equally similar to the query, the bounds cannot tell them apart. Then
  a search reads its share of vectors for nothing, and takes longer than without a copy.
- A damaged vector that no search has to read is not noticed by it.
- The first search of a large scope after a start takes several times as long.

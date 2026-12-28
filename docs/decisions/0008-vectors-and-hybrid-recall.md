# 0008: Embeddings, exact vector search and batch recall

Status: accepted for phase 4.

## Embeddings are optional
- Without a configured provider, nothing changes: no vector is made or searched,
  and recall is the text search of decision 0007.
- One provider is supported at first: an HTTP endpoint that takes the widely used
  `POST /embeddings` body (`model`, `input`). It works for hosted and local
  models alike. The operator sets its address, model, version, dimension and key.
- **Event text and queries are sent to that endpoint.** This is why there is no
  default. The address must use TLS unless it is on the same machine. The key is
  read from the environment and never logged or returned.

## Storing vectors
- Vectors live in RocksDB, in a column family of their own. A generation is one
  model name, version and dimension. Its ID is the first part of every key, so
  vectors of two models can never meet in one search.
- After the generation come the tenant, scope and event. One scope is therefore
  one range of keys, and a search reads nothing outside it.
- A vector is stored with unit length, next to the number of the change it was
  made from. Wrong dimensions, zero length, infinity and NaN are refused.
- A batch of vectors is a large write. A power loss while it is synced can leave
  its later parts in the log without an earlier page. The server drops such a
  final write, unless the missing page may have held other writes too. Then
  startup stops, as for any other damage. This includes a torn write that lacks
  the first page of one of its 32 KiB blocks, about one page in eight. Somebody
  then has to decide whether to cut the log or to restore a backup.
- The first write since a start is an exception. It goes to a new log that
  `FORMAT` does not name yet, so it was never confirmed and is always dropped if
  it is not whole.
- If dropping a write leaves its log empty, `FORMAT` names that log first. A start
  after another crash then does not take it for a log that lost its writes. All
  older logs must still be whole.
- A disk that loses pages it had confirmed is not a power loss, but can look like
  one. Losing one page can cost the last confirmed write. Losing a longer run of
  pages can cost all writes from the first of them on. Only the length of the
  confirmed log, stored separately, could show this. That would take two more
  syncs for each large write.
- An older server cannot open a store that has this column family.

## Following the change log
- Each generation follows the same change log as the text index, in order, with
  its own position per tenant. The vectors and the position are written in one
  batch, so a crash only repeats provider calls.
- Text is sent in batches, never while a store lock is held. Before the write,
  each event's change number is checked again, and a stale vector is dropped.
- After a failed call, the tenant's next batch is half as large, down to one
  event. This finds a text that the provider cannot handle, and a size that a
  slow provider can. Batches then grow again by one event each.
- The server also sends a harmless text to see whether the provider works at all.
  If not, everything waits for 1 to 60 seconds and no event is blamed. This
  includes a refused key or model.
- An event that is refused alone, or fails alone 8 times over two minutes while
  the harmless text works, is recorded as skipped until the model or its version
  changes. Other tenants go on meanwhile. An event refused with status 429 is
  never skipped, since that is usually a quota. It waits up to about a minute
  between tries.
- Only the first 8 KiB of a text are embedded, or less if the provider refuses
  that much. Text search covers all of it.
- If one tenant's change log is damaged, only its vectors stop advancing. They
  could not be made again, so older generations are kept until it is repaired.
- Captures and text search never wait for any of this.
- When the model changes, a new generation starts empty and is searched as far
  as it goes. The old one is kept until the new one has caught up, and is then
  deleted, so a mistaken setting does not throw away paid work. Texts that the new
  model refuses count as handled, so their old vectors are deleted too.

## Searching
- Search is exact: it compares the query with every vector of the scope. Large
  scopes get a copy in memory that makes this faster, see decision 0016.
- Results are ordered by cosine similarity, then the highest event ID. Only
  similarities above a minimum count, 0 unless the operator sets one.
- Both searches give up to the limit plus 20 candidates. They are merged by
  reciprocal rank: the sum of 1/(60 + rank) over the lists that name an event,
  then the highest event ID. An event appears once.
- A vector hit is only a suggestion. Like a text hit, it is read from the store
  and its access and change number are checked again before delivery.
- The query is embedded once, after access has been checked. The call has 800 ms.
  If it fails, the answer is the text search alone.
- Every answer says what happened, in `semantic`: `off`, `ok`, `partial` (some
  events of the scope have no vector yet, or were skipped) or `unavailable`.
- The newest change of each scope is stored, so `partial` and `up_to_date` depend
  on that scope alone and never on activity in one that the caller may not see.
- A recall sets aside the memory for its reply before it calls the provider. This
  also limits how many calls one caller can have open.

## Batch recall
- `POST /v1/recall/batch` takes 1 to 7 different scopes, for an agent and six
  peers, and one query. Scopes times events per scope may be at most 100.
- The answer has one entry per scope, in the order asked: its layers, or
  `denied`. A scope that does not exist and one that the caller may not read give
  the same entry. If every scope is denied, the answer is the same 403 as for a
  single one.
- Denied scopes are settled before anything is searched or embedded. They change
  no other entry: the text budget is divided equally over all scopes asked for,
  so an unused share stays unused.
- Each scope is checked again at delivery. If one is revoked meanwhile, it turns
  to `denied` and the others stay.

## Comparing the rankings
- The text search results, queries and relevant events are frozen in the
  repository before any vector code exists.
- Hybrid recall must not be worse: the lower end of the 95% confidence interval
  of the difference in evidence recall@10 must be at least -0.01.
- The test vectors are synthetic. They show that merging works when embeddings
  carry some meaning. They say nothing about the quality of a real model.

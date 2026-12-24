# 0007: Text index and recall

Status: accepted for phase 3, before its code

RocksDB stays the only source of truth. The text index (Tantivy) finds candidate
IDs. Every candidate is then read from RocksDB and checked again, so the index
can be deleted at any time without losing anything.

## Following the change log
- Every source change is already written to the change log in the same batch as
  its event. Phase 3 adds replace and remove entries next to insert.
- One indexer applies each tenant's changes in order. It replaces documents by
  event ID, so applying a change twice leaves one document.
- New changes are committed to the index at most every half second, unless more
  than one page of them is waiting. Each commit competes with captures for the
  disk: committing every 20 ms cost them up to 15% of their throughput.
- The applied position of every tenant is stored **inside the index commit**.
  Text and position therefore become durable together, and a crash at any moment
  only repeats work.
- Tantivy adds checksums to its data files but not to the small files that list
  them and hold the position. One flipped bit there brought a removed event back
  in a test. AnvayDB adds a checksum to those too, in the same atomic write.
- An event is `indexed` once a search reader that can see it is open, not when
  its job ends.

## Generations and rebuilds
- Each generation is a folder under `/data/index/text` with a manifest naming its
  format, analyzer and store. A small file names the live one, and is replaced
  atomically.
- To rebuild a missing, damaged or incompatible generation, the newest change of
  every tenant is noted first and all events are read after that. Replaying the
  changes since the noted position then corrects whatever changed during the
  read. That gives the same result as a database snapshot, without holding one
  open for the whole rebuild. The new generation goes live once it covers what
  was newest when that read ended, since under constant writes the very end may
  never be reached. The live name is switched last. Readers keep the
  old generation until they finish.
- If the change log is damaged, or index files are lost while the server runs,
  the generation cannot follow any more. It keeps answering, marked as behind,
  until a rebuilt one replaces it. A full or read-only disk causes no rebuild,
  since that would not help. Indexing goes on once the disk can be written.
- If a tenant's list of events is damaged, a rebuild replays all of its changes
  instead. If its change log is damaged too, or its count of changes, the rebuild cannot finish and search
  stays unavailable for all tenants, because they share one index. The store then
  has to be repaired. Failed attempts are repeated after 5 to 60 seconds.
- The generation named live stays on the disk until a new one replaces it, so a
  rebuild needs room for both.
- A damaged event is left out of the index and of recall, with an error in the
  server's log. An error of the disk that may pass is tried again instead. While
  it lasts, indexing waits, because skipping the event could lose it for search.
- While no complete generation exists, recall answers 503 `INDEX_REBUILDING`. It
  never returns an empty success. A readable but lagging index answers, and says
  how far behind it is.

## Recall
- Scopes are exact, as elsewhere. Descendants are never read implicitly.
- The `recall` grant is checked before the search and again on delivery.
- **Results do not depend on data the caller cannot read.** Word statistics
  over the whole index would let one tenant's text change another's ranking, so
  scoring uses only the requested scope's documents. Scores are not returned.
- Ties are broken by newest observation, then highest event ID, so that equal requests
  get equal answers.
- Words are split on Unicode boundaries, lower-cased and compatibility-folded.
  Exact IDs and domains match as a whole and by their parts.
- Words are indexed twice: as written, and as their English root. "Reject" finds
  "rejected", but a match on the word as written counts for more. Words in other
  scripts have no root form yet and match as written. There is no stop-word list.
- JSON is shown as readable text built from its fields, and searched as that text.
- Content is untrusted. It is returned as data with its source, never as advice.
- Only the `events` layer has data in this phase. The other known layers return
  empty lists. An unknown layer is an error.
- `max_text_bytes` limits all texts together. Each result may use an equal share
  of what the results before it left over. A cut text is marked, and a lookup
  returns all of it.
- A reply says whether its scope has events that the search could not see yet. It
  looks at the scope's own changes, so other scopes do not show. Only a backlog
  of 200 changes or more in the tenant is reported as behind without looking.
- An event whose text changed after it was indexed is left out until the index
  has the new text, since it may no longer match.

## Opening the server to a network
A container listens on a network, so decision 0002's limits come first: open
connections, memory held by unsent replies, and the time a reply may take.

- 512 connections. The operating system keeps the next ones waiting.
- A connection may be idle for 30 seconds, a request may take 60 seconds, and the
  client may take 30 seconds to read a reply. Time counts for the whole reply, so
  reading a byte at a time gains nothing.
- 128 MiB for replies that are not read yet, and 32 MiB for one caller, set aside
  before a reply is built. Without it a request waits 5 seconds and then gets a
  503 `SERVER_BUSY`.

These limits keep one slow caller from stopping the others. They are no defence
against a flood of connections, which belongs to a proxy in front of the server.

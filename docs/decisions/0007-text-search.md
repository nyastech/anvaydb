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
- While no complete generation exists, recall answers 503 `INDEX_REBUILDING`. It
  never returns an empty success. A readable but lagging index answers, and says
  how far behind it is.

## Recall
- Scopes are exact, as elsewhere. Descendants are never read implicitly.
- The `recall` grant is checked before the search and again on delivery.
- **Results do not depend on data the caller cannot read.** Word statistics
  over the whole index would let one tenant's text change another's ranking, so
  scoring uses only the requested scope's documents. Scores are not returned.
- Ties are broken by newest observation, then event ID, so that equal requests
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

## Opening the server to a network
A container listens on a network, so decision 0002's limits come first: open
connections, memory held by unsent replies, and the time a reply may take.

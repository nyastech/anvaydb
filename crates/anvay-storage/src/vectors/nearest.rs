//! Exact search among the vectors of one scope. See
//! `docs/decisions/0016-faster-vector-search.md`.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use anvay_core::ScopePath;
use rocksdb::{DBPinnableSlice, Direction, IteratorMode, ReadOptions, Snapshot};
use uuid::Uuid;

use super::copies::{Copied, Copy, TOGETHER, View};
use super::rounded::{Rounded, average};
use super::{NUMBER_BYTES, Near, Nearest, SEQUENCE_BYTES, UnitVector, VectorSet, end_of};
use crate::keys::VECTORS;
use crate::{Store, StoreError};

/// Scans run in order, so reading ahead saves waiting for the disk.
const READ_AHEAD: usize = 1024 * 1024;
/// Vectors read at once. Few searches need more than two times this.
const READ_TOGETHER: usize = 32;
/// Reading one vector costs as much as comparing with about eight in a row. A search that
/// would need more than its share compares with all of them.
const SHARE: usize = 8;
const MOST_READ: usize = 1_024;
/// The center of a copy is the average of so many vectors.
const AVERAGED: usize = 256;

/// The best so far, at most `limit`.
struct Best {
    heap: BinaryHeap<Reverse<Near>>,
    limit: usize,
    minimum: f32,
}

impl Best {
    fn new(limit: usize, minimum: f32) -> Self {
        Self { heap: BinaryHeap::with_capacity(limit + 1), limit, minimum }
    }

    fn add(&mut self, near: Near) {
        if near.similarity > self.minimum {
            self.heap.push(Reverse(near));
            if self.heap.len() > self.limit {
                self.heap.pop();
            }
        }
    }

    /// Whether nothing with at most this similarity can still get in. An equal one can, if
    /// its ID is higher.
    fn is_closed_to(&self, similarity: f32) -> bool {
        self.heap.len() == self.limit
            && self.heap.peek().is_none_or(|Reverse(worst)| similarity < worst.similarity)
    }

    fn into_nearest(self, skipped: bool) -> Nearest {
        let found = self.heap.into_sorted_vec().into_iter().map(|Reverse(near)| near).collect();
        Nearest { found, skipped }
    }
}

/// The change number of a stored vector and its numbers, which are empty if it was skipped.
fn split(value: &[u8], dimension: usize) -> Result<(u64, &[u8]), StoreError> {
    let (sequence, vector) =
        value.split_first_chunk::<SEQUENCE_BYTES>().ok_or(StoreError::Corrupt)?;
    if !vector.is_empty() && vector.len() != dimension * NUMBER_BYTES {
        return Err(StoreError::Corrupt);
    }
    Ok((u64::from_le_bytes(*sequence), vector))
}

impl Store {
    /// Compares the query with every vector of exactly this scope, and returns up
    /// to `limit` that are more similar than `minimum`. It checks no access.
    ///
    /// # Errors
    /// Fails if the query has another dimension, or a vector cannot be read.
    pub fn nearest(
        &self, set: &VectorSet, tenant: Uuid, scope: &ScopePath, query: &UnitVector, limit: usize,
        minimum: f32,
    ) -> Result<Nearest, StoreError> {
        let dimension = set.space.dimension;
        if query.dimension() != dimension {
            return Err(StoreError::Inconsistent("the query has another dimension"));
        }
        let prefix = set.scope_key(tenant, scope).into_bytes();
        let best = || Best::new(limit, minimum);
        if let Some((view, snapshot)) = self.copies.view(&prefix, || self.db.snapshot()) {
            let source = Source { store: self, snapshot, prefix: &prefix, view: &view };
            let nearest = source.nearest(query, best())?;
            self.copies.count(nearest.is_some());
            if let Some(nearest) = nearest {
                return Ok(nearest);
            }
        }
        let (mut best, mut skipped, mut count) = (best(), 0, 0);
        self.each_vector(&prefix, dimension, |event_id, sequence, vector| {
            if vector.is_empty() {
                skipped += 1;
            } else {
                count += 1;
                best.add(Near { event_id, sequence, similarity: query.similarity(vector) });
            }
            true
        })?;
        self.copy_scope(&prefix, [count, skipped], dimension);
        Ok(best.into_nearest(skipped > 0))
    }

    /// How the copies of large scopes are used.
    #[must_use]
    pub fn copied_vectors(&self) -> Copied {
        self.copies.totals()
    }

    /// Goes through the vectors of a scope for as long as `each` returns true.
    fn each_vector(
        &self, prefix: &[u8], dimension: usize, mut each: impl FnMut(Uuid, u64, &[u8]) -> bool,
    ) -> Result<(), StoreError> {
        let mut options = ReadOptions::default();
        // A large scope would push everything else out of the cache.
        options.fill_cache(false);
        options.set_readahead_size(READ_AHEAD);
        options.set_iterate_upper_bound(end_of(prefix.to_vec()));
        let mode = IteratorMode::From(prefix, Direction::Forward);
        for entry in self.db.iterator_cf_opt(self.family(VECTORS)?, options, mode) {
            let (key, value) = entry?;
            let id = key.strip_prefix(prefix).ok_or(StoreError::Corrupt)?;
            let event_id = Uuid::from_slice(id).map_err(|_| StoreError::Corrupt)?;
            let (sequence, vector) = split(&value, dimension)?;
            if !each(event_id, sequence, vector) {
                break;
            }
        }
        Ok(())
    }

    /// Copies a scope for the next searches, if it is large and there is room.
    fn copy_scope(&self, prefix: &[u8], count: [usize; 2], dimension: usize) {
        let Some(load) = self.copies.start(prefix, count, dimension) else { return };
        let numbers = |vector: &[u8]| -> Vec<f32> {
            let (stored, _) = vector.as_chunks::<NUMBER_BYTES>();
            stored.iter().map(|number| f32::from_le_bytes(*number)).collect()
        };
        let mut first = Vec::with_capacity(AVERAGED);
        let center = self.each_vector(prefix, dimension, |_, _, vector| {
            if !vector.is_empty() {
                first.push(numbers(vector));
            }
            first.len() < AVERAGED
        });
        let mut copy = Copy::new(average(&first, dimension));
        drop(first);
        let read = self.each_vector(prefix, dimension, |event_id, sequence, vector| {
            if vector.is_empty() {
                copy.skip(event_id);
            } else {
                copy.put(event_id, sequence, &numbers(vector));
            }
            !copy.events().is_multiple_of(TOGETHER) || load.has_room(&copy)
        });
        // The search itself has succeeded, and the next one reports it if it cannot.
        if center.and(read).is_ok() {
            load.finish(copy);
        }
    }
}

/// A copy, and the store at the same moment. A search with both sees one state, whatever is
/// written meanwhile.
struct Source<'a> {
    store: &'a Store,
    snapshot: Snapshot<'a>,
    prefix: &'a [u8],
    view: &'a View,
}

impl Source<'_> {
    /// The same result as comparing with every vector, but read are only those that can be
    /// in it. Returns nothing if the copy cannot tell.
    fn nearest(&self, query: &UnitVector, mut best: Best) -> Result<Option<Nearest>, StoreError> {
        let view = self.view;
        let most = (view.len() / SHARE).min(MOST_READ);
        if view.changing.len() > most {
            return Ok(None);
        }
        let skipped = self.compare_changing(query, &mut best)? || view.skipped;
        let mut possible = view.possible(&Rounded::new(query, &view.center), best.minimum);
        // The highest bound first, so that the search can end early.
        let mut beyond = None;
        if most < possible.len() {
            let (_, next, _) = possible.select_nth_unstable_by(most, |a, b| b.0.total_cmp(&a.0));
            beyond = Some(next.0);
            possible.truncate(most);
        }
        possible.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
        for together in possible.chunks(READ_TOGETHER) {
            if together.first().is_some_and(|(most, _)| best.is_closed_to(*most)) {
                return Ok(Some(best.into_nearest(skipped)));
            }
            if !self.compare(together, query, &mut best)? {
                return Ok(None);
            }
        }
        let is_complete = beyond.is_none_or(|most| best.is_closed_to(most));
        Ok(is_complete.then(|| best.into_nearest(skipped)))
    }

    /// Reads what the store had of these events.
    fn read(
        &self, events: impl Iterator<Item = Uuid>,
    ) -> Result<Vec<Result<Option<DBPinnableSlice<'_>>, rocksdb::Error>>, StoreError> {
        let keys: Vec<_> = events.map(|id| [self.prefix, id.as_bytes()].concat()).collect();
        let mut options = ReadOptions::default();
        options.fill_cache(false);
        options.set_snapshot(&self.snapshot);
        let family = self.store.family(VECTORS)?;
        Ok(self.store.db.batched_multi_get_cf_opt(family, &keys, false, &options))
    }

    /// Compares with the events that a write is changing, as the store has them. Returns
    /// whether one is skipped.
    fn compare_changing(&self, query: &UnitVector, best: &mut Best) -> Result<bool, StoreError> {
        let mut skipped = false;
        let events = self.view.changing.iter().copied();
        for (event_id, value) in events.clone().zip(self.read(events)?) {
            let Some(value) = value? else { continue };
            let (sequence, vector) = split(&value, query.dimension())?;
            if vector.is_empty() {
                skipped = true;
            } else {
                best.add(Near { event_id, sequence, similarity: query.similarity(vector) });
            }
        }
        Ok(skipped)
    }

    /// Reads these vectors and compares them. Returns false if one is not what the copy was
    /// made from. That should never be, and only the store is right then.
    fn compare(
        &self, places: &[(f32, usize)], query: &UnitVector, best: &mut Best,
    ) -> Result<bool, StoreError> {
        let entries = places.iter().filter_map(|(_, place)| self.view.entry(*place));
        // The others were compared already.
        let entries = entries.filter(|entry| !self.view.changing.contains(&entry.event_id));
        let entries: Vec<_> = entries.collect();
        let values = self.read(entries.iter().map(|entry| entry.event_id))?;
        for (entry, value) in entries.iter().zip(values) {
            let Some(value) = value? else { return Ok(false) };
            let (sequence, vector) = split(&value, query.dimension())?;
            if sequence != entry.sequence || vector.is_empty() {
                return Ok(false);
            }
            let similarity = query.similarity(vector);
            best.add(Near { event_id: entry.event_id, sequence, similarity });
        }
        Ok(true)
    }
}

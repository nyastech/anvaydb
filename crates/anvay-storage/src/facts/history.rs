//! Versions that are no longer known, so that those known at one moment are found
//! without reading the others.
//!
//! This is a relational interval tree. All moments are the leaves of a binary
//! tree, and a version is under the lowest inner node that divides its recorded
//! time. The path from the root to a moment passes every node that can hold a
//! version known then. Under a node, one side is ordered by start and one by end,
//! so that reading stops at the first version that was not known.

use anvay_core::{Span, Timestamp, Version};
use rocksdb::{Direction, IteratorMode, Snapshot, WriteBatch};
use uuid::Uuid;

use super::Space;
use crate::keys::{KNOWLEDGE, Key, Kind};
use crate::records::decode;
use crate::{Store, StoreError};

/// Keeps times before 1970 in order too.
const fn ordered(moment: Timestamp) -> u64 {
    moment.as_micros().cast_unsigned() ^ (1 << 63)
}

/// How far above the leaves the lowest node is that covers both.
const fn height(first: u64, last: u64) -> u32 {
    (first ^ last).bit_width()
}

/// The node of this height on the path to `moment`. Moments from it on are on its
/// right side.
const fn node(moment: u64, height: u32) -> u64 {
    if height == 0 {
        return moment;
    }
    let half = 1 << (height - 1);
    (moment & !(half | (half - 1))) | half
}

impl Space<'_> {
    fn under(self, kind: Kind, claim_id: Uuid, height: u32, node: u64) -> Key {
        self.versions(kind, claim_id).number(height.into()).number(node)
    }

    /// Where a closed version is, by its start and by its end.
    pub(super) fn closed(
        self, claim_id: Uuid, number: (u64, u64), version: &Version,
    ) -> Result<[Vec<u8>; 2], StoreError> {
        let Span { from, to: Some(to) } = version.recorded else { return Err(StoreError::Corrupt) };
        // It was last known just before its end.
        let (first, last) = (ordered(from), ordered(to) - 1);
        let height = height(first, last);
        Ok([(Kind::ClosedByStart, first), (Kind::ClosedByEnd, last)].map(|(kind, edge)| {
            let key = self.under(kind, claim_id, height, node(last, height)).number(edge);
            key.number(number.0).number(number.1).into_bytes()
        }))
    }
}

impl Store {
    /// Stores a closed version. `number` is different for each of the claim.
    pub(super) fn put_closed(
        &self, batch: &mut WriteBatch, space: Space<'_>, claim_id: Uuid, number: (u64, u64),
        version: &Version,
    ) -> Result<(), StoreError> {
        for key in space.closed(claim_id, number, version)? {
            self.put(batch, KNOWLEDGE, &key, version)?;
        }
        Ok(())
    }

    /// Passes each version that was known at `moment` and is closed to `each`,
    /// with its stored size. `changed` spans the claim's first and last change.
    /// Returns in how many places it looked.
    pub(super) fn closed_at(
        &self, view: &Snapshot<'_>, space: Space<'_>, claim_id: Uuid, moment: Timestamp,
        changed: (Timestamp, Timestamp), mut each: impl FnMut(Version, usize),
    ) -> Result<usize, StoreError> {
        let (created, latest) = changed;
        // Nothing was known before, and nothing was closed after.
        if moment < created || moment >= latest {
            return Ok(0);
        }
        let moment = ordered(moment);
        let mut places = 0;
        for height in 0..=height(ordered(created), ordered(latest)) {
            places += 1;
            let node = node(moment, height);
            let after = moment >= node;
            let kind = if after { Kind::ClosedByEnd } else { Kind::ClosedByStart };
            let prefix = space.under(kind, claim_id, height, node);
            let start = if after { prefix.clone().number(moment) } else { prefix.clone() };
            let (prefix, start) = (prefix.into_bytes(), start.into_bytes());
            let mode = IteratorMode::From(&start, Direction::Forward);
            for entry in view.iterator_cf(self.family(KNOWLEDGE)?, mode) {
                let (key, value) = entry?;
                let Some(edge) = key.strip_prefix(prefix.as_slice()) else { break };
                let edge = edge.first_chunk().ok_or(StoreError::Corrupt)?;
                if !after && u64::from_be_bytes(*edge) > moment {
                    break;
                }
                each(decode(&value)?, value.len());
            }
        }
        Ok(places)
    }
}

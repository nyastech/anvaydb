//! What becomes of votes when their events are erased.

use std::collections::{BTreeMap, BTreeSet};

use anvay_core::{Principal, ScopePath};
use rocksdb::{Direction, IteratorMode, WriteBatch};
use serde::de::DeserializeOwned;
use uuid::Uuid;

use super::{Cast, Placed, Post, Rival, Space, head_key, placed_key};
use crate::changes::sequence_key;
use crate::keys::{BELIEFS, Key};
use crate::records::decode;
use crate::{Store, StoreError};

impl Store {
    /// Purges the votes of these events, which an erasure with this first change covers.
    /// Returns whether there were any, also when it is repeated after a failure.
    pub(crate) fn purge_votes_of(
        &self, tenant: Uuid, scope: &ScopePath, change: u64, event_ids: impl Iterator<Item = Uuid>,
    ) -> Result<bool, StoreError> {
        let mut beliefs: BTreeMap<Uuid, BTreeMap<Uuid, Option<Uuid>>> = BTreeMap::new();
        for event_id in event_ids {
            let placed: Option<Placed> = self.get(BELIEFS, &placed_key(tenant, event_id))?;
            if let Some(Placed { belief_id, thread }) = placed {
                beliefs.entry(belief_id).or_default().insert(event_id, thread);
            }
        }
        for (belief_id, erased) in &beliefs {
            self.purge_belief(Space { tenant, scope }, *belief_id, change, erased)?;
        }
        Ok(!beliefs.is_empty())
    }

    /// Drops where the vote of an event was, once it is purged.
    pub(crate) fn forget_place(
        &self, batch: &mut WriteBatch, tenant: Uuid, event_id: Uuid,
    ) -> Result<(), StoreError> {
        self.delete(batch, BELIEFS, &placed_key(tenant, event_id))
    }

    /// What can be read under a prefix that ends in an event ID. The rest is logged.
    fn readable<T: DeserializeOwned>(&self, prefix: Key) -> Result<Vec<(Uuid, T)>, StoreError> {
        let prefix = prefix.into_bytes();
        let start = IteratorMode::From(&prefix, Direction::Forward);
        let mut found = Vec::new();
        for entry in self.db.iterator_cf(self.family(BELIEFS)?, start) {
            let (key, value) = entry?;
            let Some(id) = key.strip_prefix(prefix.as_slice()) else { break };
            let event_id = Uuid::from_slice(id).map_err(|_| StoreError::Corrupt)?;
            match decode(&value) {
                Ok(value) => found.push((event_id, value)),
                Err(error) => tracing::error!(%event_id, %error, "a vote cannot be read"),
            }
        }
        Ok(found)
    }

    /// Whether a belief has a review that is not one of these, readable or not.
    fn has_others(
        &self, space: Space<'_>, belief_id: Uuid, erased: &BTreeMap<Uuid, Option<Uuid>>,
    ) -> Result<bool, StoreError> {
        let prefix = space.votes(belief_id).into_bytes();
        let start = IteratorMode::From(&prefix, Direction::Forward);
        for entry in self.db.iterator_cf(self.family(BELIEFS)?, start) {
            let (key, _) = entry?;
            let Some(id) = key.strip_prefix(prefix.as_slice()) else { break };
            let event_id = Uuid::from_slice(id).map_err(|_| StoreError::Corrupt)?;
            if !erased.contains_key(&event_id) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The reviews that one of the erased ones had replaced, by belief. An erased decision
    /// does not bring back an earlier one.
    fn replaced(
        &self, space: Space<'_>, belief_id: Uuid, change: u64,
        erased: &BTreeMap<Uuid, Option<Uuid>>,
    ) -> Result<BTreeSet<(Uuid, Uuid)>, StoreError> {
        let is_gone = |event_id: &Uuid| erased.contains_key(event_id);
        let rival = |post| Rival { post, erased: Some(change) };
        let mut replaced = BTreeSet::new();
        let casts: Vec<(Uuid, Cast)> = self.readable(space.votes(belief_id))?;
        let mut rivals: BTreeMap<&Principal, Vec<Rival>> = BTreeMap::new();
        for (_, cast) in casts.iter().filter(|(event_id, _)| is_gone(event_id)) {
            rivals.entry(&cast.reviewer).or_default().push(rival(cast.post(belief_id)));
        }
        for (event_id, cast) in casts.iter().filter(|(event_id, _)| !is_gone(event_id)) {
            let post = cast.post(belief_id);
            let mut rivals = rivals.get(&cast.reviewer).into_iter().flatten();
            if !cast.replaced && rivals.any(|rival| rival.replaces(&post)) {
                replaced.insert((belief_id, *event_id));
            }
        }
        let threads: BTreeSet<_> = erased.values().flatten().collect();
        for thread in threads {
            let posts: Vec<(Uuid, Post)> = self.readable(space.posts(*thread))?;
            let gone: Vec<_> =
                posts.iter().filter(|(id, _)| is_gone(id)).map(|(_, post)| rival(*post)).collect();
            let left = posts.iter().filter(|(event_id, _)| !is_gone(event_id));
            let hit = left.filter(|(_, post)| gone.iter().any(|gone| gone.replaces(post)));
            replaced.extend(hit.map(|(event_id, post)| (post.belief_id, *event_id)));
        }
        Ok(replaced)
    }

    /// `erased` has the events with the threads that they are in.
    fn purge_belief(
        &self, space: Space<'_>, belief_id: Uuid, change: u64,
        erased: &BTreeMap<Uuid, Option<Uuid>>,
    ) -> Result<(), StoreError> {
        // Without the lock, since a belief can have very many reviews. Those that arrive
        // meanwhile are newer than the erasure, so it had not replaced them.
        let replaced = self.replaced(space, belief_id, change, erased)?;
        let _guard = self.begin_last()?;
        let mut batch = WriteBatch::default();
        for (belief_id, event_id) in replaced {
            let key = space.vote(belief_id, event_id);
            // Another purge may have deleted it.
            match self.get::<Cast>(BELIEFS, &key) {
                Err(error) if error.is_damage() => {}
                cast => {
                    if let Some(cast) = cast? {
                        self.put(&mut batch, BELIEFS, &key, &Cast { replaced: true, ..cast })?;
                    }
                }
            }
        }
        for (event_id, thread) in erased {
            self.delete(&mut batch, BELIEFS, &space.vote(belief_id, *event_id))?;
            if let Some(thread) = thread {
                self.delete(&mut batch, BELIEFS, &space.post(*thread, *event_id))?;
            }
        }
        let head = head_key(space.tenant, belief_id);
        let is_there = self.db.get_pinned_cf(self.family(BELIEFS)?, &head)?.is_some();
        if is_there && !self.has_others(space, belief_id, erased)? {
            self.delete(&mut batch, BELIEFS, &head)?;
            let sequence = self.advance(&mut batch, &sequence_key(space.tenant), 1)?;
            self.log_belief(&mut batch, space, belief_id, sequence)?;
        }
        self.commit(batch)
    }
}

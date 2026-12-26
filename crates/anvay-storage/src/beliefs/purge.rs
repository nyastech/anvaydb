//! What becomes of votes when their events are erased.

use std::collections::{BTreeMap, BTreeSet};

use anvay_core::{Principal, ScopePath};
use rocksdb::{Direction, IteratorMode, WriteBatch};
use uuid::Uuid;

use super::{Cast, Placed, Post, Rival, Space, head_key, placed_key};
use crate::changes::sequence_key;
use crate::keys::BELIEFS;
use crate::records::decode;
use crate::{Store, StoreError};

/// The votes of a belief that can be read, and the events of the others.
type Casts = (Vec<(Uuid, Cast)>, BTreeSet<Uuid>);

impl Store {
    /// Purges the votes of these events, which an erasure with this first change covers. Returns whether there were any. It can be
    /// repeated after any failure.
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

    /// All votes that can be read, and whether there are others.
    fn casts(&self, space: Space<'_>, belief_id: Uuid) -> Result<Casts, StoreError> {
        let prefix = space.votes(belief_id).into_bytes();
        let mode = IteratorMode::From(&prefix, Direction::Forward);
        let (mut casts, mut damaged) = (Vec::new(), BTreeSet::new());
        for entry in self.db.iterator_cf(self.family(BELIEFS)?, mode) {
            let (key, value) = entry?;
            let Some(id) = key.strip_prefix(prefix.as_slice()) else { break };
            let event_id = Uuid::from_slice(id).map_err(|_| StoreError::Corrupt)?;
            match decode(&value) {
                Ok(cast) => casts.push((event_id, cast)),
                Err(_) => {
                    damaged.insert(event_id);
                }
            }
        }
        Ok((casts, damaged))
    }

    /// `erased` has the events with the threads that they are in.
    fn purge_belief(
        &self, space: Space<'_>, belief_id: Uuid, change: u64,
        erased: &BTreeMap<Uuid, Option<Uuid>>,
    ) -> Result<(), StoreError> {
        let _guard = self.begin_last()?;
        let mut batch = WriteBatch::default();
        let (casts, damaged) = self.casts(space, belief_id)?;
        let mut left = damaged.iter().any(|event_id| !erased.contains_key(event_id));
        // An erased decision does not bring back the one that it had replaced.
        let (gone, others): (Vec<_>, Vec<_>) =
            casts.into_iter().partition(|(event_id, _)| erased.contains_key(event_id));
        let mut rivals: BTreeMap<Principal, Vec<Rival>> = BTreeMap::new();
        for (_, cast) in gone {
            let rival = Rival { post: cast.post(belief_id), erased: Some(change) };
            rivals.entry(cast.reviewer).or_default().push(rival);
        }
        for (event_id, cast) in others {
            left = true;
            let post = cast.post(belief_id);
            let mut rivals = rivals.get(&cast.reviewer).into_iter().flatten();
            if !cast.replaced && rivals.any(|rival| rival.replaces(&post)) {
                let key = space.vote(belief_id, event_id);
                self.put(&mut batch, BELIEFS, &key, &Cast { replaced: true, ..cast })?;
            }
        }
        let threads: BTreeSet<_> = erased.values().flatten().collect();
        for thread in threads {
            self.note_replaced(&mut batch, space, *thread, change, erased)?;
        }
        for (event_id, thread) in erased {
            self.delete(&mut batch, BELIEFS, &space.vote(belief_id, *event_id))?;
            self.delete(&mut batch, BELIEFS, &placed_key(space.tenant, *event_id))?;
            if let Some(thread) = thread {
                self.delete(&mut batch, BELIEFS, &space.post(*thread, *event_id))?;
            }
        }
        if !left {
            self.delete(&mut batch, BELIEFS, &head_key(space.tenant, belief_id))?;
            let sequence = self.advance(&mut batch, &sequence_key(space.tenant), 1)?;
            self.log_belief(&mut batch, space, belief_id, sequence)?;
        }
        self.commit(batch)
    }

    /// Notes at the reviews of a thread that one of the erased ones had replaced them.
    fn note_replaced(
        &self, batch: &mut WriteBatch, space: Space<'_>, thread: Uuid, change: u64,
        erased: &BTreeMap<Uuid, Option<Uuid>>,
    ) -> Result<(), StoreError> {
        let mut posts = Vec::new();
        for (key, post) in self.scan::<Post>(BELIEFS, &space.posts(thread).into_bytes())? {
            posts.push((Uuid::from_bytes(*key.last_chunk().ok_or(StoreError::Corrupt)?), post));
        }
        let gone = posts.iter().filter(|(event_id, _)| erased.contains_key(event_id));
        let gone: Vec<_> =
            gone.map(|(_, post)| Rival { post: *post, erased: Some(change) }).collect();
        for (event_id, post) in posts {
            if erased.contains_key(&event_id) || !gone.iter().any(|gone| gone.replaces(&post)) {
                continue;
            }
            let key = space.vote(post.belief_id, event_id);
            let cast: Option<Cast> = self.get(BELIEFS, &key)?;
            if let Some(cast) = cast {
                self.put(batch, BELIEFS, &key, &Cast { replaced: true, ..cast })?;
            }
        }
        Ok(())
    }
}

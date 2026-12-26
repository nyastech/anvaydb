//! Counts the reviews that an earlier version stored, once.

use std::collections::{BTreeMap, BTreeSet};

use anvay_core::Review;
use rocksdb::{Direction, IteratorMode, WriteBatch};
use uuid::Uuid;

use super::{Placed, placed_key};
use crate::changes::sequence_key;
use crate::keys::{BELIEFS, EVENTS, Key, Kind, META, VOTES_LISTED};
use crate::records::{Event, decode};
use crate::{Store, StoreError};

/// Reviews in one write.
const REVIEWS_PER_WRITE: usize = 500;

impl Store {
    /// If it is interrupted, the next start repeats it, which changes no vote.
    pub(crate) fn list_votes(&self) -> Result<(), StoreError> {
        if self.get::<bool>(META, VOTES_LISTED)?.is_some() {
            return Ok(());
        }
        let prefix = Key::global(Kind::Event).into_bytes();
        let mode = IteratorMode::From(&prefix, Direction::Forward);
        let mut found = Vec::new();
        for entry in self.db.iterator_cf(self.family(EVENTS)?, mode) {
            let entry = match entry.map_err(StoreError::from) {
                Err(error) if error.is_damage() => {
                    // Tried again at the next start. All else can go on.
                    tracing::error!(%error, "not all earlier reviews can be read");
                    return self.count_reviews(&found);
                }
                entry => entry?,
            };
            let (key, value) = entry;
            if !key.starts_with(&prefix) {
                break;
            }
            let Some((tenant, _)) = key.get(1..).and_then(<[u8]>::split_first_chunk) else {
                return Err(StoreError::Corrupt);
            };
            // No answer can show a damaged event either.
            let Ok(event) = decode::<Event>(&value) else { continue };
            let tenant = Uuid::from_bytes(*tenant);
            if let Ok(Some(review)) = Review::read(&event.request, &event.actor)
                // It may have been counted before an interruption, and changed since.
                && self.get::<Placed>(BELIEFS, &placed_key(tenant, event.event_id))?.is_none()
            {
                found.push((tenant, event, review));
            }
            if found.len() == REVIEWS_PER_WRITE {
                self.count_reviews(&std::mem::take(&mut found))?;
            }
        }
        self.count_reviews(&found)?;
        let _guard = self.begin()?;
        let mut batch = WriteBatch::default();
        self.put(&mut batch, META, VOTES_LISTED, &true)?;
        self.commit(batch)
    }

    fn count_reviews(&self, reviews: &[(Uuid, Event, Review)]) -> Result<(), StoreError> {
        if reviews.is_empty() {
            return Ok(());
        }
        let _guard = self.begin()?;
        let mut batch = WriteBatch::default();
        let mut new: BTreeMap<Uuid, BTreeSet<Uuid>> = BTreeMap::new();
        for (tenant, event, review) in reviews {
            let scope = &event.request.scope;
            if self.is_new_belief(*tenant, scope, review)? {
                new.entry(*tenant).or_default().insert(review.topic.id(scope));
            }
        }
        let mut next = BTreeMap::new();
        for (tenant, beliefs) in &new {
            let by = beliefs.len() as u64;
            next.insert(*tenant, self.advance(&mut batch, &sequence_key(*tenant), by)? + 1 - by);
        }
        for (tenant, event, review) in reviews {
            let belief_id = review.topic.id(&event.request.scope);
            let is_new = new.get_mut(tenant).is_some_and(|new| new.remove(&belief_id));
            let added = next.get_mut(tenant).filter(|_| is_new).map(|next| {
                *next += 1;
                *next - 1
            });
            self.add_vote(&mut batch, *tenant, event, review, added)?;
        }
        self.commit(batch)
    }
}

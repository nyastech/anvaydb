//! Counts the reviews that an earlier version stored, and lists its episodes, once.

use std::collections::{BTreeMap, BTreeSet};

use anvay_core::{Review, ScopePath};
use rocksdb::{Direction, IteratorMode, WriteBatch};
use uuid::Uuid;

use super::{Placed, Space, placed_key};
use crate::changes::sequence_key;
use crate::episodes::is_episode;
use crate::keys::{BELIEFS, EVENTS, Key, Kind, META, VOTES_LISTED};
use crate::records::{Event, decode};
use crate::{Store, StoreError};

/// Events in one write.
const EVENTS_PER_WRITE: usize = 500;

/// Their contents may be large, so also at most so many bytes, and the event beyond them.
const BYTES_PER_WRITE: usize = 8 * 1024 * 1024;

/// An event with its tenant, and its review if that still has to be counted.
type Earlier = (Uuid, Event, Option<Review>);

impl Store {
    /// False if the scope may have reviews of an earlier version that could not be read.
    pub(crate) fn are_votes_listed(
        &self, tenant: Uuid, scope: &ScopePath,
    ) -> Result<bool, StoreError> {
        let unlisted = Space { tenant, scope }.under(Kind::UnlistedVotes).into_bytes();
        let beliefs = self.family(BELIEFS)?;
        Ok(self.are_all_listed()? && self.db.get_pinned_cf(beliefs, unlisted)?.is_none())
    }

    fn are_all_listed(&self) -> Result<bool, StoreError> {
        Ok(self.get::<bool>(META, VOTES_LISTED)?.is_some())
    }

    /// Notes the scope of an event that cannot be read, by the event's key.
    fn note_unlisted(&self, event: &[u8]) -> Result<(), StoreError> {
        tracing::error!("an earlier event cannot be read, and may be a review");
        // The key has the kind, the tenant and the scope, and ends in the sequence.
        let scope = event.get(1..event.len().saturating_sub(8)).ok_or(StoreError::Corrupt)?;
        let key = [&[Kind::UnlistedVotes as u8], scope].concat();
        self.note(BELIEFS, &key)
    }

    /// If it is interrupted, the next start repeats it, which changes no vote.
    pub(crate) fn list_votes(&self) -> Result<(), StoreError> {
        if self.are_all_listed()? {
            return Ok(());
        }
        let prefix = Key::global(Kind::Event).into_bytes();
        let mode = IteratorMode::From(&prefix, Direction::Forward);
        let (mut found, mut bytes) = (Vec::new(), 0);
        for entry in self.db.iterator_cf(self.family(EVENTS)?, mode) {
            let entry = match entry.map_err(StoreError::from) {
                Err(error) if error.is_damage() => {
                    // Tried again at the next start. Until then, answers about beliefs
                    // say that something could not be read. All else can go on.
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
            let Ok(event) = decode::<Event>(&value) else {
                // Trying again would not help.
                self.note_unlisted(&key)?;
                continue;
            };
            let tenant = Uuid::from_bytes(*tenant);
            let review = self.uncounted(tenant, &event)?;
            if review.is_some() || event.request.labels.iter().any(|label| is_episode(label)) {
                bytes += value.len();
                found.push((tenant, event, review));
            }
            if found.len() == EVENTS_PER_WRITE || bytes >= BYTES_PER_WRITE {
                bytes = 0;
                self.count_reviews(&std::mem::take(&mut found))?;
            }
        }
        self.count_reviews(&found)?;
        self.note(META, VOTES_LISTED)
    }

    fn note(&self, family: &str, key: &[u8]) -> Result<(), StoreError> {
        let _guard = self.begin()?;
        let mut batch = WriteBatch::default();
        self.put(&mut batch, family, key, &true)?;
        self.commit(batch)
    }

    /// The review in an event, unless it was counted before an interruption. Its vote may
    /// have changed since.
    fn uncounted(&self, tenant: Uuid, event: &Event) -> Result<Option<Review>, StoreError> {
        let review = Review::read(&event.request, &event.actor).unwrap_or_default();
        let placed = || self.get::<Placed>(BELIEFS, &placed_key(tenant, event.event_id));
        Ok(if review.is_some() && placed()?.is_none() { review } else { None })
    }

    fn count_reviews(&self, events: &[Earlier]) -> Result<(), StoreError> {
        if events.is_empty() {
            return Ok(());
        }
        let _guard = self.begin()?;
        let mut batch = WriteBatch::default();
        let mut new: BTreeMap<Uuid, BTreeSet<Uuid>> = BTreeMap::new();
        let reviews = || {
            events
                .iter()
                .filter_map(|(tenant, event, review)| Some((tenant, event, review.as_ref()?)))
        };
        for (tenant, event, review) in reviews() {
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
        for (tenant, event, _) in events {
            self.add_member(&mut batch, *tenant, event)?;
        }
        for (tenant, event, review) in reviews() {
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

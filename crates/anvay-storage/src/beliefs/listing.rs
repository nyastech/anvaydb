//! Counts the reviews that an earlier version stored, and lists its episodes, once.

use std::collections::{BTreeMap, BTreeSet};

use anvay_core::{Review, ScopePath};
use rocksdb::{Direction, IteratorMode, WriteBatch};
use uuid::Uuid;

use super::{Cast, Placed, Space, placed_key};
use crate::changes::sequence_key;
use crate::episodes::is_episode;
use crate::erasure::Erasure;
use crate::keys::{BELIEFS, ERASURES, EVENTS, Key, Kind, META, VOTES_LISTED};
use crate::records::{Event, decode};
use crate::{Store, StoreError};

/// Events in one write.
const EVENTS_PER_WRITE: usize = 500;

/// Their contents may be large, so also at most so many bytes, and the event beyond them.
const BYTES_PER_WRITE: usize = 8 * 1024 * 1024;

/// An event with its tenant, and its review if that still has to be counted.
type Earlier = (Uuid, Event, Option<Review>);

/// Which votes were erased.
#[derive(Default)]
struct VotePurges {
    /// The last erasure with votes in each scope of each tenant, by its first change.
    last: BTreeMap<(Uuid, ScopePath), u64>,
    /// Tenants with an erasure that cannot be read. What it erased is not known.
    unknown: BTreeSet<Uuid>,
}

/// The key of the same event under another kind.
fn with_kind(kind: Kind, key: &[u8]) -> Vec<u8> {
    [&[kind as u8], key.get(1..).unwrap_or_default()].concat()
}

fn tenant_of(key: &[u8]) -> Result<Uuid, StoreError> {
    let tenant = key.get(1..).and_then(<[u8]>::first_chunk).ok_or(StoreError::Corrupt)?;
    Ok(Uuid::from_bytes(*tenant))
}

impl Store {
    /// False if the scope may have reviews of an earlier version that could not be read.
    pub(crate) fn are_votes_listed(
        &self, tenant: Uuid, scope: &ScopePath,
    ) -> Result<bool, StoreError> {
        let unlisted = Space { tenant, scope }.under(Kind::UnlistedVotes).into_bytes();
        let start = IteratorMode::From(&unlisted, Direction::Forward);
        let next = self.db.iterator_cf(self.family(BELIEFS)?, start).next().transpose()?;
        Ok(self.are_all_listed()? && next.is_none_or(|(key, _)| !key.starts_with(&unlisted)))
    }

    pub(super) fn are_all_listed(&self) -> Result<bool, StoreError> {
        Ok(self.get::<bool>(META, VOTES_LISTED)?.is_some())
    }

    /// Looks again at the events that could not be read. They may have been restored.
    fn list_unlisted(&self) -> Result<(), StoreError> {
        let prefix = Key::global(Kind::UnlistedVotes).into_bytes();
        let start = IteratorMode::From(&prefix, Direction::Forward);
        let mut purges = None;
        for entry in self.db.iterator_cf(self.family(BELIEFS)?, start) {
            let (key, _) = entry?;
            if !key.starts_with(&prefix) {
                break;
            }
            match self.get::<Event>(EVENTS, &with_kind(Kind::Event, &key)) {
                Err(error) if error.is_damage() => {
                    tracing::error!(%error, "an earlier event cannot be read, and may be a review");
                    continue;
                }
                event => {
                    if let Some(event) = event? {
                        let tenant = tenant_of(&key)?;
                        let review = self.uncounted(tenant, &event)?;
                        let purges = match &mut purges {
                            Some(purges) => purges,
                            none => none.insert(self.vote_purges()?),
                        };
                        if review.is_some() && purges.unknown.contains(&tenant) {
                            continue;
                        }
                        self.count_reviews(&[(tenant, event, review)], purges)?;
                    }
                }
            }
            let _guard = self.begin()?;
            let mut batch = WriteBatch::default();
            self.delete(&mut batch, BELIEFS, &key)?;
            self.commit(batch)?;
        }
        Ok(())
    }

    /// If it is interrupted, the next start repeats it, which changes no vote.
    pub(crate) fn list_votes(&self) -> Result<(), StoreError> {
        if !self.are_all_listed()? {
            self.list_all()?;
        }
        self.list_unlisted()
    }

    /// Erasures of an earlier version are not among them, since there were no votes yet.
    fn vote_purges(&self) -> Result<VotePurges, StoreError> {
        let prefix = Key::global(Kind::Erasure).into_bytes();
        let start = IteratorMode::From(&prefix, Direction::Forward);
        let mut purges = VotePurges::default();
        for entry in self.db.iterator_cf(self.family(ERASURES)?, start) {
            let (key, value) = entry?;
            if !key.starts_with(&prefix) {
                break;
            }
            match decode::<Erasure>(&value) {
                Ok(erasure) => {
                    if let Some(change) = erasure.purged_votes() {
                        let place = (tenant_of(&key)?, erasure.scope);
                        let last = purges.last.entry(place).or_default();
                        *last = change.max(*last);
                    }
                }
                Err(error) => {
                    tracing::error!(%error, "an erasure cannot be read");
                    purges.unknown.insert(tenant_of(&key)?);
                }
            }
        }
        Ok(purges)
    }

    fn list_all(&self) -> Result<(), StoreError> {
        let purges = self.vote_purges()?;
        let prefix = Key::global(Kind::Event).into_bytes();
        let mode = IteratorMode::From(&prefix, Direction::Forward);
        let (mut found, mut bytes) = (Vec::new(), 0);
        for entry in self.db.iterator_cf(self.family(EVENTS)?, mode) {
            let entry = match entry.map_err(StoreError::from) {
                Err(error) if error.is_damage() => {
                    // Tried again at the next start. Until then, answers about beliefs
                    // say that something could not be read. All else can go on.
                    tracing::error!(%error, "not all earlier reviews can be read");
                    return self.count_reviews(&found, &purges);
                }
                entry => entry?,
            };
            let (key, value) = entry;
            if !key.starts_with(&prefix) {
                break;
            }
            let Ok(event) = decode::<Event>(&value) else {
                // Its scope says so, and each start looks at it again.
                self.note(BELIEFS, &with_kind(Kind::UnlistedVotes, &key))?;
                continue;
            };
            let tenant = tenant_of(&key)?;
            let review = self.uncounted(tenant, &event)?;
            if review.is_some() && purges.unknown.contains(&tenant) {
                self.note(BELIEFS, &with_kind(Kind::UnlistedVotes, &key))?;
                continue;
            }
            if review.is_some() || event.request.labels.iter().any(|label| is_episode(label)) {
                bytes += value.len();
                found.push((tenant, event, review));
            }
            if found.len() == EVENTS_PER_WRITE || bytes >= BYTES_PER_WRITE {
                bytes = 0;
                self.count_reviews(&std::mem::take(&mut found), &purges)?;
            }
        }
        self.count_reviews(&found, &purges)?;
        self.note(META, VOTES_LISTED)
    }

    fn note(&self, family: &str, key: &[u8]) -> Result<(), StoreError> {
        let _guard = self.begin()?;
        let mut batch = WriteBatch::default();
        self.put(&mut batch, family, key, &true)?;
        self.commit(batch)
    }

    /// Whether the review in an event has a vote that can count. A later review that is
    /// there may still have taken its place.
    pub(crate) fn has_vote(
        &self, tenant: Uuid, scope: &ScopePath, event_id: Uuid,
    ) -> Result<bool, StoreError> {
        let placed = match self.get::<Placed>(BELIEFS, &placed_key(tenant, event_id)) {
            Err(error) if error.is_damage() => return Ok(false),
            placed => placed?,
        };
        let Some(Placed { belief_id, .. }) = placed else { return Ok(false) };
        match self.get::<Cast>(BELIEFS, &Space { tenant, scope }.vote(belief_id, event_id)) {
            Err(error) if error.is_damage() => Ok(false),
            cast => Ok(cast?.is_some_and(|cast| !cast.replaced)),
        }
    }

    /// The review in an event, unless it was counted before an interruption. Its vote may
    /// have changed since.
    fn uncounted(&self, tenant: Uuid, event: &Event) -> Result<Option<Review>, StoreError> {
        let review = Review::read(&event.request, &event.actor).unwrap_or_default();
        let placed = || self.get::<Placed>(BELIEFS, &placed_key(tenant, event.event_id));
        Ok(if review.is_some() && placed()?.is_none() { review } else { None })
    }

    fn count_reviews(&self, events: &[Earlier], purges: &VotePurges) -> Result<(), StoreError> {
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
            // A later decision may have replaced it and be gone. Nobody can tell any more,
            // and an erased decision must not bring back an earlier one.
            let since = purges.last.get(&(*tenant, event.request.scope.clone()));
            let replaced = since.is_some_and(|change| event.sequence < *change);
            self.add_vote(&mut batch, *tenant, event, review, replaced, added)?;
        }
        self.commit(batch)
    }
}

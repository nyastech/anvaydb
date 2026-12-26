//! Events of one run or conversation. See `docs/decisions/0011-learning-from-reviews.md`.

use anvay_core::{Action, Modality, ScopePath, Timestamp};
use rocksdb::{Direction, IteratorMode, Snapshot, WriteBatch};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::keys::{BELIEFS, Key, Kind};
use crate::records::{Event, decode};
use crate::{Identity, Store, StoreError};

/// Events of one episode that are looked at, and with erased ones that are not purged.
const MAX_MEMBERS: usize = 1_000;
const MAX_READS: usize = 20_000;

/// What is known about an event of an episode without reading it.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct Member {
    observed_at: Timestamp,
    modality: Modality,
}

/// The events of one scope that have the same label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Episode {
    pub label: String,
    pub started_at: Timestamp,
    pub ended_at: Timestamp,
    /// How many there are, not counting those that were not looked at.
    pub count: usize,
    /// There are later ones that were not looked at.
    pub more: bool,
    /// Some of the events, feedback first, and otherwise in order.
    pub events: Vec<Event>,
}

/// Whether events with this label belong together.
#[must_use]
pub fn is_episode(label: &str) -> bool {
    ["run:", "conversation:"].iter().any(|kind| label.starts_with(kind) && label.len() > kind.len())
}

fn place(tenant: Uuid, scope: &ScopePath, label: &str) -> Key {
    Key::tenant(Kind::Member, tenant).text(scope.as_str()).text(label)
}

impl Store {
    /// Adds an event to its episodes.
    pub(crate) fn add_member(
        &self, batch: &mut WriteBatch, tenant: Uuid, event: &Event,
    ) -> Result<(), StoreError> {
        let request = &event.request;
        let member = Member { observed_at: request.observed_at, modality: request.modality };
        for label in request.labels.iter().filter(|label| is_episode(label)) {
            let key = place(tenant, &request.scope, label).fixed(event.event_id.as_bytes());
            self.put(batch, BELIEFS, &key.into_bytes(), &member)?;
        }
        Ok(())
    }

    /// Takes an event out of the episodes that its labels name.
    pub(crate) fn delete_member(
        &self, batch: &mut WriteBatch, tenant: Uuid, scope: &ScopePath, labels: &[String],
        event_id: Uuid,
    ) -> Result<(), StoreError> {
        for label in labels.iter().filter(|label| is_episode(label)) {
            let key = place(tenant, scope, label).fixed(event_id.as_bytes());
            self.delete(batch, BELIEFS, &key.into_bytes())?;
        }
        Ok(())
    }

    /// The events of an episode that are not erased, and whether there may be more.
    fn members(
        &self, view: &Snapshot<'_>, tenant: Uuid, scope: &ScopePath, label: &str,
    ) -> Result<(Vec<(Uuid, Member)>, bool), StoreError> {
        let prefix = place(tenant, scope, label).into_bytes();
        let hiding = self.is_erasing_at(view, tenant, scope)?;
        let mut found = Vec::new();
        let start = IteratorMode::From(&prefix, Direction::Forward);
        let mut left = 0;
        for (count, entry) in view.iterator_cf(self.family(BELIEFS)?, start).enumerate() {
            let (key, value) = entry?;
            let Some(id) = key.strip_prefix(prefix.as_slice()) else { break };
            let event_id = Uuid::from_slice(id).map_err(|_| StoreError::Corrupt)?;
            if count == MAX_READS {
                return Ok((found, true));
            }
            // Erased ones take no place of others, or a purge would change the answer.
            if hiding && self.is_erased_at(view, tenant, event_id)? {
                continue;
            }
            if left == MAX_MEMBERS {
                return Ok((found, true));
            }
            left += 1;
            // One damaged record must not hide the others.
            match decode(&value) {
                Ok(member) => found.push((event_id, member)),
                Err(error) => {
                    tracing::error!(%event_id, %error, "an event of an episode cannot be read");
                }
            }
        }
        Ok((found, false))
    }

    /// The episode with this label, and up to `most` of its events. Nothing if no event is
    /// left.
    ///
    /// # Errors
    /// Returns [`StoreError::Denied`] unless the caller may recall the scope.
    pub fn episode(
        &self, identity: &Identity, scope: &ScopePath, label: &str, most: usize,
        clock: impl FnOnce() -> Timestamp,
    ) -> Result<Option<Episode>, StoreError> {
        let view = self.snapshot();
        self.check_access_at(&view, identity, scope, Action::Recall, clock)?;
        let tenant = identity.tenant();
        let (mut found, more) = self.members(&view, tenant, scope, label)?;
        let times = || found.iter().map(|(_, member)| member.observed_at);
        let (Some(started_at), Some(ended_at)) = (times().min(), times().max()) else {
            return Ok(None);
        };
        let count = found.len();
        found.sort_by_key(|(event_id, member)| {
            (member.modality != Modality::Feedback, member.observed_at, *event_id)
        });
        let mut events = Vec::new();
        for (event_id, _) in found.into_iter().take(most) {
            match self.event_in(&view, tenant, event_id) {
                Err(error) if error.is_damage() => {
                    tracing::error!(%event_id, %error, "an event cannot be read");
                }
                event => events.extend(event?.filter(|event| event.request.scope == *scope)),
            }
        }
        let label = label.to_owned();
        Ok(Some(Episode { label, started_at, ended_at, count, more, events }))
    }
}

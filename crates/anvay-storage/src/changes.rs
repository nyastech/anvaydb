//! The ordered log of source changes that search indexes follow. See
//! `docs/decisions/0007-text-search.md`.

use anvay_core::Content;
use rocksdb::{Direction, IteratorMode, Snapshot, WriteBatch};
use uuid::Uuid;

use crate::capture::{event_key, location_key};
use crate::keys::{ACCESS, BELIEFS, CHANGES, EVENTS, KNOWLEDGE, Key, Kind, META};
use crate::records::{Change, Event, EventLocation, decode};
use crate::rows::Entry;
use crate::{Store, StoreError};

/// One entry of a tenant's change log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoggedChange {
    pub sequence: u64,
    pub change: Change,
}

pub fn sequence_key(tenant: Uuid) -> Vec<u8> {
    Key::tenant(Kind::Sequence, tenant).into_bytes()
}

pub fn change_key(tenant: Uuid, sequence: u64) -> Vec<u8> {
    Key::tenant(Kind::Change, tenant).number(sequence).number(0).into_bytes()
}

fn tenant_prefix() -> Vec<u8> {
    Key::global(Kind::Tenant).into_bytes()
}

fn tenant_ids(
    entries: impl Iterator<Item = Entry>, prefix: &[u8],
) -> Result<Vec<Uuid>, StoreError> {
    let mut tenants = Vec::new();
    for entry in entries {
        // Its value says nothing, so damage there must not stop all others.
        let (key, _) = entry?;
        let Some(id) = key.strip_prefix(prefix) else { break };
        tenants.push(Uuid::from_slice(id).map_err(|_| StoreError::Corrupt)?);
    }
    Ok(tenants)
}

impl Store {
    /// Every tenant, whether or not it has events.
    ///
    /// # Errors
    /// Fails if the scan fails.
    pub fn tenants(&self) -> Result<Vec<Uuid>, StoreError> {
        let prefix = tenant_prefix();
        let mode = IteratorMode::From(&prefix, Direction::Forward);
        tenant_ids(self.db.iterator_cf(self.family(ACCESS)?, mode), &prefix)
    }

    pub(crate) fn tenants_at(&self, view: &Snapshot<'_>) -> Result<Vec<Uuid>, StoreError> {
        let prefix = tenant_prefix();
        let mode = IteratorMode::From(&prefix, Direction::Forward);
        tenant_ids(view.iterator_cf(self.family(ACCESS)?, mode), &prefix)
    }

    /// The sequence of the tenant's newest change, or 0 before the first.
    ///
    /// # Errors
    /// Fails if the counter cannot be read.
    pub fn newest_change(&self, tenant: Uuid) -> Result<u64, StoreError> {
        Ok(self.get(META, &sequence_key(tenant))?.unwrap_or(0))
    }

    /// Up to `limit` changes after `position`, in order. Every sequence has one
    /// change, so a gap means that the log is damaged.
    ///
    /// # Errors
    /// Fails if a change is missing or cannot be read.
    pub fn changes_after(
        &self, tenant: Uuid, position: u64, limit: usize,
    ) -> Result<Vec<LoggedChange>, StoreError> {
        // Read first, so that a change made meanwhile is not taken for a gap.
        let newest = self.newest_change(tenant)?;
        let prefix = Key::tenant(Kind::Change, tenant).into_bytes();
        let start = change_key(tenant, position + 1);
        let mode = IteratorMode::From(&start, Direction::Forward);
        let mut found = Vec::new();
        for (entry, sequence) in
            self.db.iterator_cf(self.family(CHANGES)?, mode).zip(position + 1..).take(limit)
        {
            let (key, value) = entry?;
            if !key.starts_with(&prefix) {
                break;
            }
            if *key != *change_key(tenant, sequence) {
                return Err(StoreError::Inconsistent("a change is missing from the log"));
            }
            found.push(LoggedChange { sequence, change: decode(&value)? });
        }
        let last = found.last().map_or(position, |change| change.sequence);
        if last < newest && found.len() < limit {
            return Err(StoreError::Inconsistent("the newest changes are missing from the log"));
        }
        Ok(found)
    }

    /// Up to `limit` of the tenant's event IDs after `after`, in order.
    ///
    /// # Errors
    /// Fails if the scan fails.
    pub fn event_ids_after(
        &self, tenant: Uuid, after: Option<Uuid>, limit: usize,
    ) -> Result<Vec<Uuid>, StoreError> {
        self.ids_after(EVENTS, Kind::EventById, tenant, after, limit)
    }

    /// Up to `limit` of the tenant's claim IDs after `after`, in order.
    ///
    /// # Errors
    /// Fails if the scan fails.
    pub fn claim_ids_after(
        &self, tenant: Uuid, after: Option<Uuid>, limit: usize,
    ) -> Result<Vec<Uuid>, StoreError> {
        self.ids_after(KNOWLEDGE, Kind::ClaimPlace, tenant, after, limit)
    }

    /// Up to `limit` of the tenant's belief IDs after `after`, in order.
    ///
    /// # Errors
    /// Fails if the scan fails.
    pub fn belief_ids_after(
        &self, tenant: Uuid, after: Option<Uuid>, limit: usize,
    ) -> Result<Vec<Uuid>, StoreError> {
        self.ids_after(BELIEFS, Kind::Belief, tenant, after, limit)
    }

    /// For records whose key is the tenant and an ID.
    fn ids_after(
        &self, family: &str, kind: Kind, tenant: Uuid, after: Option<Uuid>, limit: usize,
    ) -> Result<Vec<Uuid>, StoreError> {
        let prefix = Key::tenant(kind, tenant).into_bytes();
        let start =
            Key::tenant(kind, tenant).fixed(after.unwrap_or_default().as_bytes()).into_bytes();
        let mode = IteratorMode::From(&start, Direction::Forward);
        let mut found = Vec::new();
        for entry in self.db.iterator_cf(self.family(family)?, mode) {
            let (key, _) = entry?;
            let Some(id) = key.strip_prefix(prefix.as_slice()) else { break };
            let id = Uuid::from_slice(id).map_err(|_| StoreError::Corrupt)?;
            if after == Some(id) {
                continue;
            }
            if found.len() == limit {
                break;
            }
            found.push(id);
        }
        Ok(found)
    }

    /// An event as it is now, for the server's own indexing. It checks no
    /// access, so nothing from it may reach a caller.
    ///
    /// # Errors
    /// Fails if a record cannot be read.
    pub fn event_to_index(
        &self, tenant: Uuid, event_id: Uuid,
    ) -> Result<Option<Event>, StoreError> {
        // Another change can fall between the two reads, so look again.
        while let Some(location) = self.location(tenant, event_id)? {
            if let Some(event) = self.event_at(tenant, &location)? {
                return Ok(Some(event));
            }
            let again = self.location(tenant, event_id)?;
            if again.is_some_and(|again| again.sequence == location.sequence) {
                return Err(StoreError::Corrupt);
            }
        }
        Ok(None)
    }

    pub(crate) fn log_change(
        &self, batch: &mut WriteBatch, tenant: Uuid, sequence: u64, change: Change,
    ) -> Result<(), StoreError> {
        self.put(batch, CHANGES, &change_key(tenant, sequence), &change)
    }

    /// Gives an event new content under a new revision. For tests until phase 5
    /// adds public corrections: it checks no access and queues no job.
    ///
    /// # Errors
    /// Fails if the event does not exist or the write is not durable.
    #[doc(hidden)]
    pub fn replace_event(
        &self, tenant: Uuid, event_id: Uuid, content: Content,
    ) -> Result<u64, StoreError> {
        self.change_event(tenant, event_id, Some(content))
    }

    /// Removes an event and its content. For tests of what
    /// follows the change log. It checks no access, and purges nothing.
    ///
    /// # Errors
    /// Fails if the event does not exist or the write is not durable.
    #[doc(hidden)]
    pub fn remove_event(&self, tenant: Uuid, event_id: Uuid) -> Result<u64, StoreError> {
        self.change_event(tenant, event_id, None)
    }

    fn change_event(
        &self, tenant: Uuid, event_id: Uuid, content: Option<Content>,
    ) -> Result<u64, StoreError> {
        let _guard = self.begin()?;
        let missing = || StoreError::Inconsistent("the event to change does not exist");
        let location = self.location(tenant, event_id)?.ok_or_else(missing)?;
        let event: Event = self.event_at(tenant, &location)?.ok_or_else(missing)?;
        let mut batch = WriteBatch::default();
        let sequence = self.advance(&mut batch, &sequence_key(tenant), 1)?;
        let scope = location.scope;
        self.delete(&mut batch, EVENTS, &event_key(tenant, &scope, location.sequence))?;
        let change = if let Some(content) = content {
            let mut event = Event { sequence, ..event };
            event.request.content = content;
            self.put(&mut batch, EVENTS, &event_key(tenant, &scope, sequence), &event)?;
            self.mark_scope(&mut batch, tenant, &scope, sequence)?;
            let location = EventLocation { scope, sequence };
            self.put(&mut batch, EVENTS, &location_key(tenant, event_id), &location)?;
            Change::Replace { event_id }
        } else {
            self.delete(&mut batch, EVENTS, &location_key(tenant, event_id))?;
            Change::Remove { event_id }
        };
        self.log_change(&mut batch, tenant, sequence, change)?;
        self.commit(batch)?;
        Ok(sequence)
    }
}

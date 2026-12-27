//! Reads that turn search candidates into results.

use std::collections::BTreeMap;
use std::sync::PoisonError;

use anvay_core::{Action, ScopePath, Timestamp};
use rocksdb::{Direction, IteratorMode, WriteBatch};
use uuid::Uuid;

use crate::capture::{event_key, location_key};
use crate::keys::{EVENTS, Key, Kind, META};
use crate::records::{Event, EventLocation, decode};
use crate::{Identity, Store, StoreError};

/// One damaged event must not hide the others.
fn undamaged<T>(
    event_id: Uuid, record: Result<Option<T>, StoreError>,
) -> Result<Option<T>, StoreError> {
    match record {
        Err(error) if error.is_damage() => {
            tracing::error!(%event_id, %error, "an event cannot be read, so recall leaves it out");
            Ok(None)
        }
        other => other,
    }
}

impl Store {
    /// Passes the candidates that are still as the index saw them to `each`, in
    /// order, until it returns `false`. A candidate is an event ID with the
    /// number of the change that the index last saw for it.
    ///
    /// Returns `false` if a candidate was left out because its event has changed
    /// since, so that the index is behind.
    ///
    /// Access and every event are read from one view, taken now, so a result
    /// never outlives the permission or the event it depends on.
    ///
    /// # Errors
    /// Returns [`StoreError::Denied`] unless the caller may recall the scope.
    pub fn recall(
        &self, identity: &Identity, scope: &ScopePath,
        candidates: impl IntoIterator<Item = (Uuid, u64)>, clock: impl FnOnce() -> Timestamp,
        mut each: impl FnMut(Event) -> bool,
    ) -> Result<bool, StoreError> {
        let view = self.snapshot();
        self.check_access_at(&view, identity, scope, Action::Recall, clock)?;
        let tenant = identity.tenant();
        let mut unchanged = true;
        for (event_id, sequence) in candidates {
            let key = location_key(tenant, event_id);
            let location = self.get_at::<EventLocation>(&view, EVENTS, &key);
            let Some(now) = undamaged(event_id, location)? else { continue };
            // The index only suggests. What it says about scopes is not trusted.
            if now.scope != *scope {
                continue;
            }
            if now.sequence != sequence {
                unchanged = false;
                continue;
            }
            let event = self.get_at(&view, EVENTS, &event_key(tenant, scope, sequence));
            let Some(event) = undamaged(event_id, event)? else { continue };
            if !each(event) {
                break;
            }
        }
        Ok(unchanged)
    }

    /// The number of the newest change to an event that still exists. It checks
    /// no access.
    ///
    /// # Errors
    /// Fails if a record cannot be read.
    pub fn event_revision(&self, tenant: Uuid, event_id: Uuid) -> Result<Option<u64>, StoreError> {
        Ok(self.location(tenant, event_id)?.map(|location| location.sequence))
    }

    /// Whether a change after `position` added, replaced or erased an event of this
    /// scope. The tenant's other scopes do not affect the answer, or it would tell
    /// a caller about scopes that they may not see.
    ///
    /// # Errors
    /// Fails if the record cannot be read.
    pub fn scope_changed_after(
        &self, tenant: Uuid, scope: &ScopePath, position: u64,
    ) -> Result<bool, StoreError> {
        if self.unmarked.lock().unwrap_or_else(PoisonError::into_inner).contains(&tenant) {
            return Ok(true);
        }
        let newest = self.get::<u64>(EVENTS, &newest_key(tenant, scope));
        match newest {
            // Unknown, so it may have.
            Err(error) if error.is_damage() => Ok(true),
            newest => Ok(newest?.is_some_and(|newest| newest > position)),
        }
    }

    /// Records that a change added or replaced an event of this scope.
    pub(crate) fn mark_scope(
        &self, batch: &mut WriteBatch, tenant: Uuid, scope: &ScopePath, sequence: u64,
    ) -> Result<(), StoreError> {
        if sequence == 1 {
            // The tenant's first change, so none before it can lack this record.
            self.mark_tenant(batch, tenant)?;
        }
        self.put(batch, EVENTS, &newest_key(tenant, scope), &sequence)
    }

    /// Records the newest change of every scope, once for each tenant. Tenants for
    /// which damage makes this impossible count as changed everywhere, and are tried
    /// again at the next start.
    pub(crate) fn mark_old_scopes(&self) -> Result<(), StoreError> {
        for tenant in self.tenants()? {
            match self.get::<bool>(META, &marked_key(tenant)) {
                Ok(Some(true)) => continue,
                Err(error) if !error.is_damage() => return Err(error),
                _ => {}
            }
            match self.mark_scopes_of(tenant) {
                Err(error) if error.is_damage() => {
                    tracing::error!(%error, "the newest changes of a tenant cannot be found");
                    self.unmarked.lock().unwrap_or_else(PoisonError::into_inner).insert(tenant);
                }
                marked => marked?,
            }
        }
        Ok(())
    }

    /// Records that the newest changes of a tenant are kept, and will be. All builds
    /// that can open the store since facts exist keep them.
    pub(crate) fn mark_tenant(
        &self, batch: &mut WriteBatch, tenant: Uuid,
    ) -> Result<(), StoreError> {
        self.put(batch, META, &marked_key(tenant), &true)
    }

    /// Takes them from the keys of the events and from their locations, since each may
    /// know of an event that damage hides from the other. No search can find an event
    /// that both have lost, so it does not count. A higher number that is recorded stays.
    fn mark_scopes_of(&self, tenant: Uuid) -> Result<(), StoreError> {
        let _guard = self.begin()?;
        let mut newest = self.newest_locations(tenant)?;
        let prefix = Key::tenant(Kind::Event, tenant).into_bytes();
        // The highest key of each scope, from the last scope to the first.
        let mut before = Key::tenant(Kind::Event, tenant).fixed(&[u8::MAX; 4]).into_bytes();
        loop {
            let mode = IteratorMode::From(&before, Direction::Reverse);
            let next = self.db.iterator_cf(self.family(EVENTS)?, mode).next().transpose()?;
            let Some((key, _)) = next.filter(|(key, _)| key.starts_with(&prefix)) else { break };
            let (start, sequence) = key.split_last_chunk().ok_or(StoreError::Corrupt)?;
            let scope = start.get(prefix.len() + 4..).ok_or(StoreError::Corrupt)?;
            let scope = std::str::from_utf8(scope).map_err(|_| StoreError::Corrupt)?;
            let scope = ScopePath::parse(scope).map_err(|_| StoreError::Corrupt)?;
            let known = newest.entry(scope).or_default();
            *known = u64::from_be_bytes(*sequence).max(*known);
            before = start.to_vec();
        }
        if newest.is_empty() {
            return Ok(());
        }
        let mut batch = WriteBatch::default();
        self.mark_tenant(&mut batch, tenant)?;
        for (scope, found) in newest {
            let marked = match self.get(EVENTS, &newest_key(tenant, &scope)) {
                Err(error) if error.is_damage() => None,
                marked => marked?,
            };
            self.mark_scope(&mut batch, tenant, &scope, found.max(marked.unwrap_or(0)))?;
        }
        self.commit(batch)
    }

    /// The highest number in each scope among the locations that can be read.
    fn newest_locations(&self, tenant: Uuid) -> Result<BTreeMap<ScopePath, u64>, StoreError> {
        let mut newest = BTreeMap::new();
        let prefix = Key::tenant(Kind::EventById, tenant).into_bytes();
        let mode = IteratorMode::From(&prefix, Direction::Forward);
        for entry in self.db.iterator_cf(self.family(EVENTS)?, mode) {
            let (key, value) = entry?;
            if !key.starts_with(&prefix) {
                break;
            }
            let Ok(EventLocation { scope, sequence, .. }) = decode(&value) else { continue };
            let known = newest.entry(scope).or_default();
            *known = sequence.max(*known);
        }
        Ok(newest)
    }
}

fn marked_key(tenant: Uuid) -> Vec<u8> {
    Key::tenant(Kind::ScopesMarked, tenant).into_bytes()
}

fn newest_key(tenant: Uuid, scope: &ScopePath) -> Vec<u8> {
    Key::tenant(Kind::NewestInScope, tenant).text(scope.as_str()).into_bytes()
}

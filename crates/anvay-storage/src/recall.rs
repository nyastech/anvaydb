//! Reads that turn search candidates into results.

use std::collections::HashMap;
use std::sync::PoisonError;

use anvay_core::{Action, ScopePath, Timestamp};
use rocksdb::{Direction, IteratorMode, WriteBatch};
use uuid::Uuid;

use crate::capture::{event_key, location_key};
use crate::changes::LoggedChange;
use crate::keys::{EVENTS, Key, Kind};
use crate::records::{Change, Event, EventLocation, decode};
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

    /// Whether a change after `position` added or replaced an event of this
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
        self.put(batch, EVENTS, &newest_key(tenant, scope), &sequence)
    }

    /// Records the newest change of every scope of a tenant, unless a build that
    /// keeps these made the tenant's last change. Tenants for which damage makes
    /// this impossible count as changed everywhere.
    pub(crate) fn mark_old_scopes(&self) -> Result<(), StoreError> {
        for tenant in self.tenants()? {
            match self.is_marked(tenant) {
                Ok(true) => continue,
                Err(error) if !error.is_damage() => return Err(error),
                Ok(false) | Err(_) => {}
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

    fn is_marked(&self, tenant: Uuid) -> Result<bool, StoreError> {
        let Some(location) = self.newest_location(tenant)? else { return Ok(true) };
        let marked = self.get::<u64>(EVENTS, &newest_key(tenant, &location.scope))?;
        Ok(marked.is_some_and(|marked| marked >= location.sequence))
    }

    /// Where the event of the tenant's last change is, if older builds could have made
    /// that change. Only builds that keep the newest changes know facts or remove
    /// events.
    fn newest_location(&self, tenant: Uuid) -> Result<Option<EventLocation>, StoreError> {
        let newest = self.newest_change(tenant)?;
        let last = self.changes_after(tenant, newest.saturating_sub(1), 1)?;
        let Some(LoggedChange { change, .. }) = last.first() else { return Ok(None) };
        match change {
            Change::Insert { event_id } | Change::Replace { event_id } => {
                self.location(tenant, *event_id)?.ok_or(StoreError::Corrupt).map(Some)
            }
            _ => Ok(None),
        }
    }

    fn mark_scopes_of(&self, tenant: Uuid) -> Result<(), StoreError> {
        // If it is lost, the scope that changed last is unknown.
        self.newest_location(tenant)?;
        let mut newest: HashMap<ScopePath, u64> = HashMap::new();
        let prefix = Key::tenant(Kind::EventById, tenant).into_bytes();
        let mode = IteratorMode::From(&prefix, Direction::Forward);
        for entry in self.db.iterator_cf(self.family(EVENTS)?, mode) {
            let (key, location) = entry?;
            if !key.starts_with(&prefix) {
                break;
            }
            // Without this one, its scope would look older than it is.
            let EventLocation { scope, sequence } = decode(&location)?;
            let newest = newest.entry(scope).or_default();
            *newest = sequence.max(*newest);
        }
        let _guard = self.begin()?;
        let mut batch = WriteBatch::default();
        for (scope, sequence) in newest {
            // A later one may stand for an event whose location is lost.
            let marked = match self.get(EVENTS, &newest_key(tenant, &scope)) {
                Err(error) if error.is_damage() => None,
                marked => marked?,
            };
            self.mark_scope(&mut batch, tenant, &scope, sequence.max(marked.unwrap_or(0)))?;
        }
        self.commit(batch)
    }
}

fn newest_key(tenant: Uuid, scope: &ScopePath) -> Vec<u8> {
    Key::tenant(Kind::NewestInScope, tenant).text(scope.as_str()).into_bytes()
}

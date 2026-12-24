//! Reads that turn search candidates into results.

use anvay_core::{Action, ScopePath, Timestamp};
use uuid::Uuid;

use crate::capture::{event_key, location_key};
use crate::changes::LoggedChange;
use crate::keys::EVENTS;
use crate::records::{Change, Event, EventLocation};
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

    /// Whether any change after `position` added or replaced an event of this
    /// scope. Looks at no more than `limit` changes, and answers `true` if there
    /// are more, or if damage leaves it unknown. Otherwise the tenant's other scopes
    /// do not affect the answer.
    ///
    /// # Errors
    /// Fails if the log cannot be read.
    pub fn scope_changed_after(
        &self, tenant: Uuid, scope: &ScopePath, position: u64, limit: usize,
    ) -> Result<bool, StoreError> {
        let changes = match self.changes_after(tenant, position, limit) {
            Err(error) if error.is_damage() => return Ok(true),
            changes => changes?,
        };
        if changes.len() == limit {
            return Ok(true);
        }
        for LoggedChange { change, .. } in changes {
            let (Change::Insert { event_id } | Change::Replace { event_id }) = change else {
                continue;
            };
            match self.location(tenant, event_id) {
                Ok(Some(location)) if location.scope == *scope => return Ok(true),
                Err(error) if error.is_damage() => return Ok(true),
                Err(error) => return Err(error),
                Ok(_) => {}
            }
        }
        Ok(false)
    }
}

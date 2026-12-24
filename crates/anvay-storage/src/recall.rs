//! Reads that turn search candidates into results.

use anvay_core::{Action, ScopePath, Timestamp};
use uuid::Uuid;

use crate::capture::{event_key, location_key};
use crate::changes::LoggedChange;
use crate::keys::EVENTS;
use crate::records::{Change, Event, EventLocation};
use crate::{Identity, Store, StoreError};

impl Store {
    /// Passes the candidates that are still as the index saw them to `each`, in
    /// order, until it returns `false`. A candidate is an event ID with the
    /// number of the change that the index last saw for it.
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
    ) -> Result<(), StoreError> {
        let view = self.snapshot();
        self.check_access_at(&view, identity, scope, Action::Recall, clock)?;
        let tenant = identity.tenant();
        for (event_id, sequence) in candidates {
            let location: Option<EventLocation> =
                self.get_at(&view, EVENTS, &location_key(tenant, event_id))?;
            // The index only suggests. What it says about scopes is not trusted.
            if location.is_none_or(|now| now.sequence != sequence || now.scope != *scope) {
                continue;
            }
            match self.get_at(&view, EVENTS, &event_key(tenant, scope, sequence)) {
                Ok(Some(event)) => {
                    if !each(event) {
                        break;
                    }
                }
                // One damaged event must not hide the others.
                Ok(None) | Err(StoreError::Corrupt) => {
                    tracing::error!(%event_id, "an event cannot be read, so recall leaves it out");
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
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
    /// are more. The tenant's other scopes never affect a smaller answer.
    ///
    /// # Errors
    /// Fails if the log cannot be read.
    pub fn scope_changed_after(
        &self, tenant: Uuid, scope: &ScopePath, position: u64, limit: usize,
    ) -> Result<bool, StoreError> {
        let changes = self.changes_after(tenant, position, limit)?;
        if changes.len() == limit {
            return Ok(true);
        }
        for LoggedChange { change, .. } in changes {
            let (Change::Insert { event_id } | Change::Replace { event_id }) = change else {
                continue;
            };
            if self.location(tenant, event_id)?.is_some_and(|location| location.scope == *scope) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

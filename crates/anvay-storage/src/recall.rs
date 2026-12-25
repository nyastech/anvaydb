//! Reads that turn search candidates into results.

use std::collections::{BTreeMap, HashSet};
use std::sync::PoisonError;

use anvay_core::{Action, ScopePath, Timestamp};
use rocksdb::{Direction, IteratorMode, WriteBatch};
use uuid::Uuid;

use crate::capture::{event_key, location_key};
use crate::changes::LoggedChange;
use crate::keys::{EVENTS, Key, Kind, META, SCOPES_MARKED};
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

    /// Records the newest change of every scope, once. Tenants for which damage makes
    /// this impossible count as changed everywhere, and are tried again at the next
    /// start.
    pub(crate) fn mark_old_scopes(&self) -> Result<(), StoreError> {
        match self.get::<bool>(META, SCOPES_MARKED) {
            Ok(Some(true)) => return Ok(()),
            Err(error) if !error.is_damage() => return Err(error),
            _ => {}
        }
        let mut complete = true;
        for tenant in self.tenants()? {
            match self.mark_scopes_of(tenant) {
                Err(error) if error.is_damage() => {
                    tracing::error!(%error, "the newest changes of a tenant cannot be found");
                    self.unmarked.lock().unwrap_or_else(PoisonError::into_inner).insert(tenant);
                    complete = false;
                }
                marked => marked?,
            }
        }
        if !complete {
            return Ok(());
        }
        let _guard = self.begin()?;
        let mut batch = WriteBatch::default();
        self.put(&mut batch, META, SCOPES_MARKED, &true)?;
        self.commit(batch)
    }

    /// Takes them from the keys of the events, the locations and what is recorded.
    /// Each may know of an event that damage hides from the others.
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
        let (mut batch, mut highest) = (WriteBatch::default(), 0);
        for (scope, found) in newest {
            let marked = match self.get(EVENTS, &newest_key(tenant, &scope)) {
                Err(error) if error.is_damage() => None,
                marked => marked?,
            };
            let newest = found.max(marked.unwrap_or(0));
            highest = newest.max(highest);
            self.mark_scope(&mut batch, tenant, &scope, newest)?;
        }
        if highest < self.last_event_change(tenant)? {
            return Err(StoreError::Inconsistent("the scope of an event's last change is lost"));
        }
        self.commit(batch)
    }

    /// The number of the last change that added or replaced an event which was not
    /// removed later.
    fn last_event_change(&self, tenant: Uuid) -> Result<u64, StoreError> {
        let mut removed = HashSet::new();
        for before in (0..self.newest_change(tenant)?).rev() {
            for LoggedChange { sequence, change } in self.changes_after(tenant, before, 1)? {
                match change {
                    Change::Insert { event_id } | Change::Replace { event_id } => {
                        if !removed.contains(&event_id) {
                            return Ok(sequence);
                        }
                    }
                    Change::Remove { event_id } => _ = removed.insert(event_id),
                    Change::Claim { .. } => {}
                }
            }
        }
        Ok(0)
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

fn newest_key(tenant: Uuid, scope: &ScopePath) -> Vec<u8> {
    Key::tenant(Kind::NewestInScope, tenant).text(scope.as_str()).into_bytes()
}

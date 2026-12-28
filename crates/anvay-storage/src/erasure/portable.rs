//! Erasures in an export. They say what must not be stored again, and nothing of what it was.

use anvay_core::ScopePath;
use rocksdb::WriteBatch;
use uuid::Uuid;

use super::{ErasedEvent, Erasure, ErasureState, erased_key, erasure_key};
use crate::keys::{ERASURES, Kind};
use crate::portable::{ErasedRecord, ErasureRecord, Outlet, Record};
use crate::{Store, StoreError};

/// Fails unless an erasure covers changes of the log. Without any event, it ends before it
/// begins.
pub const fn check_range(first: u64, last: u64, newest: u64) -> Result<(), StoreError> {
    if first == 0 || last > newest || first - 1 > last {
        return Err(StoreError::Inconsistent("an erasure names no changes"));
    }
    Ok(())
}

impl Outlet<'_> {
    /// Fails unless an event was erased by the erasure that made this change.
    pub(crate) fn require_erased(&self, event_id: Uuid, change: u64) -> Result<(), StoreError> {
        let Self { store, view, tenant, .. } = *self;
        let erased: Option<ErasedEvent> =
            store.get_at(view, ERASURES, &erased_key(tenant, event_id))?;
        let by = erased.map(|erased| erasure_key(tenant, erased.erasure));
        let by: Option<Erasure> =
            by.map(|key| store.get_at(view, ERASURES, &key)).transpose()?.flatten();
        if by.is_some_and(|by| (by.first_change..=by.last_change).contains(&change)) {
            return Ok(());
        }
        Err(StoreError::Inconsistent("a removed event is not erased"))
    }

    /// The scope that an erased event was in.
    pub(crate) fn erased_scope(&self, event_id: Uuid) -> Result<Option<ScopePath>, StoreError> {
        let key = erased_key(self.tenant, event_id);
        let erased: Option<ErasedEvent> = self.store.get_at(self.view, ERASURES, &key)?;
        Ok(erased.map(|erased| erased.scope))
    }

    pub(crate) fn erasures(&mut self) -> Result<(), StoreError> {
        let (mut changes, mut events) = (0_u64, 0_u64);
        let newest = self.store.newest_change(self.tenant)?;
        self.read(ERASURES, Kind::Erasure, |out, key, erasure: Erasure| {
            let completed_at = match erasure.state {
                ErasureState::Hidden { .. } => {
                    return Err(StoreError::Inconsistent("an erasure began during the export"));
                }
                // Its contents are only in files that this store still has to rewrite. The
                // export has none of them.
                ErasureState::Purged { .. } => erasure.requested_at,
                ErasureState::Complete { at } => at,
            };
            let Erasure { scope, actor, requested_at, first_change, last_change, .. } = erasure;
            check_range(first_change, last_change, newest)?;
            changes =
                changes.saturating_add(last_change.saturating_add(1).saturating_sub(first_change));
            out.put(Record::Erasure(ErasureRecord {
                id: Uuid::from_slice(key).map_err(|_| StoreError::Corrupt)?,
                scope,
                actor,
                requested_at,
                completed_at,
                first_change,
                last_change,
            }))
        })?;
        self.read(ERASURES, Kind::ErasedEvent, |out, key, erased: ErasedEvent| {
            let event_id = Uuid::from_slice(key).map_err(|_| StoreError::Corrupt)?;
            let ErasedEvent { erasure, scope, sequence } = erased;
            let known = out.store.get_at(out.view, ERASURES, &erasure_key(out.tenant, erasure))?;
            if known.is_none_or(|known: Erasure| known.scope != scope) {
                return Err(StoreError::Inconsistent("an erasure is missing"));
            }
            events += 1;
            out.put(Record::Erased(ErasedRecord { event_id, erasure, scope, sequence }))
        })?;
        // Each of the log is within its own erasure. So if there are as many, none has others.
        // A restored store also knows of erased events that it never had.
        if (changes, self.gone) != (self.removed, self.removed) || events < self.removed {
            return Err(StoreError::Inconsistent("the erasures are not those of the log"));
        }
        Ok(())
    }
}

impl Store {
    pub(crate) fn import_erasure(
        &self, batch: &mut WriteBatch, tenant: Uuid, record: &ErasureRecord,
    ) -> Result<(), StoreError> {
        let ErasureRecord { id, scope, actor, .. } = record;
        // Its number in the ledger stays 0, since the ledger of this store starts after it.
        let erasure = Erasure {
            requested_at: record.requested_at,
            state: ErasureState::Complete { at: record.completed_at },
            last_change: record.last_change,
            ..Erasure::new(scope.clone(), actor.clone(), &[], record.first_change)
        };
        self.put(batch, ERASURES, &erasure_key(tenant, *id), &erasure)
    }

    pub(crate) fn import_erased(
        &self, batch: &mut WriteBatch, tenant: Uuid, record: &ErasedRecord,
    ) -> Result<(), StoreError> {
        let ErasedRecord { event_id, erasure, scope, sequence } = record;
        let known: Option<Erasure> = self.get(ERASURES, &erasure_key(tenant, *erasure))?;
        if known.is_none_or(|known| known.scope != *scope) {
            return Err(StoreError::Inconsistent("an erased event names no erasure of its scope"));
        }
        let entry = ErasedEvent { erasure: *erasure, scope: scope.clone(), sequence: *sequence };
        self.put(batch, ERASURES, &erased_key(tenant, *event_id), &entry)
    }

    /// Whether something may rest on this event of the scope: it is there, or erased.
    pub(crate) fn was_event_of(
        &self, tenant: Uuid, scope: &ScopePath, event_id: Uuid,
    ) -> Result<bool, StoreError> {
        if let Some(location) = self.location(tenant, event_id)? {
            return Ok(location.scope == *scope);
        }
        Ok(self.erased_event(tenant, event_id)?.is_some_and(|erased| erased.scope == *scope))
    }
}

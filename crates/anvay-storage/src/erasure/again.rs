//! Erasures that a store restored from a checkpoint does not have yet.

use anvay_core::{Principal, ScopePath, Timestamp};
use rocksdb::WriteBatch;
use uuid::Uuid;

use super::{ErasedEvent, Erasure, ErasureState, erased_key, erasure_key};
use crate::changes::sequence_key;
use crate::keys::ERASURES;
use crate::{Store, StoreError};

/// An erasure as the ledger has it.
pub struct Told {
    pub tenant: Uuid,
    pub id: Uuid,
    /// Its number in the ledger.
    pub control_sequence: u64,
    pub scope: ScopePath,
    pub actor: Principal,
    pub requested_at: Timestamp,
    /// Each event with its number.
    pub events: Vec<(Uuid, u64)>,
}

impl Store {
    /// Adds an erasure of the ledger to the batch. What it hides here is purged as usual.
    /// Events from after the checkpoint are only noted, since they are not in this store.
    /// The caller must hold the coordinator lock.
    pub(crate) fn erase_again(
        &self, batch: &mut WriteBatch, told: &Told,
    ) -> Result<(), StoreError> {
        let Told { tenant, id, scope, .. } = told;
        let mut found = Vec::new();
        for (event_id, sequence) in &told.events {
            match self.location(*tenant, *event_id)? {
                Some(location) if location.scope == *scope => {
                    found.push((*event_id, location.sequence));
                }
                Some(_) => {
                    return Err(StoreError::Inconsistent("the ledger names another scope"));
                }
                None => {
                    let entry =
                        ErasedEvent { erasure: *id, scope: scope.clone(), sequence: *sequence };
                    self.put(batch, ERASURES, &erased_key(*tenant, *event_id), &entry)?;
                }
            }
        }
        let newest = self.newest_change(*tenant)?;
        let mut erasure = Erasure::new(told.scope.clone(), told.actor.clone(), &found, newest + 1);
        erasure.control_sequence = told.control_sequence;
        erasure.requested_at = told.requested_at;
        if found.is_empty() {
            erasure.state = ErasureState::Complete { at: told.requested_at };
            return self.put(batch, ERASURES, &erasure_key(*tenant, *id), &erasure);
        }
        self.advance(batch, &sequence_key(*tenant), found.len() as u64)?;
        self.hide_scope(batch, *tenant, *id, &erasure, &found)
    }
}

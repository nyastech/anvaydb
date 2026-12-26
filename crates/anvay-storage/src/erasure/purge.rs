//! Deletes what is left of hidden events, and what rests on them.

use anvay_core::ScopePath;
use rocksdb::WriteBatch;
use uuid::Uuid;

use super::{Erasure, ErasureState, erasing_key, erasure_key};
use crate::capture::{event_key, receipt_key};
use crate::episodes::is_episode;
use crate::jobs::{failed_key, job_key};
use crate::keys::{ERASURES, EVENTS, JOBS};
use crate::queue::{QueueChange, queue_key};
use crate::records::{Change, EventLocation, Receipt};
use crate::{Store, StoreError};

/// Events purged in one write, so that captures get their turn in between.
const EVENTS_PER_STEP: usize = 64;

/// A hidden event, with what is needed to find its records.
struct Hidden {
    event_id: Uuid,
    sequence: u64,
    idempotency_key: Option<String>,
    labels: Vec<String>,
}

/// Only what a purge needs of an event.
#[derive(serde::Deserialize)]
struct Keyed {
    idempotency_key: Option<String>,
    labels: Vec<String>,
}

#[derive(serde::Deserialize)]
struct Stored {
    request: Keyed,
}

impl Store {
    /// Purges some of the hidden events of an erasure. Returns whether there are more.
    /// It can be repeated after any failure.
    ///
    /// # Errors
    /// Fails if a record that is needed cannot be read, or a write is not durable. All
    /// of the erasure then stays hidden.
    pub fn purge_step(&self, tenant: Uuid, id: Uuid) -> Result<bool, StoreError> {
        let missing = StoreError::Inconsistent("an erasure is missing");
        let mut erasure: Erasure = self.get(ERASURES, &erasure_key(tenant, id))?.ok_or(missing)?;
        let ErasureState::Hidden { purged_to } = erasure.state else { return Ok(false) };
        self.require_dependents(tenant, &erasure.scope)?;
        let left = usize::try_from(erasure.last_change - purged_to).unwrap_or(usize::MAX);
        let mut hidden = Vec::new();
        // Nothing here can change any more, so it needs no lock.
        for logged in self.changes_after(tenant, purged_to, left.min(EVENTS_PER_STEP))? {
            let Change::Remove { event_id } = logged.change else {
                return Err(StoreError::Inconsistent("an erasure covers another change"));
            };
            hidden.push(self.hidden(tenant, &erasure.scope, event_id)?);
        }
        let ids = || hidden.iter().map(|hidden| hidden.event_id);
        erasure.had_facts |= self.purge_claims_of(tenant, &erasure.scope, ids())?;
        let events = hidden.iter().map(|hidden| (hidden.event_id, hidden.sequence));
        let votes = self.votes_of(tenant, &erasure.scope, events)?;
        if !votes.is_empty() && !erasure.had_reviews {
            // Before any of them is gone. After a crash, nothing else tells that a review
            // which is counted only then may have been replaced.
            erasure.had_reviews = true;
            self.put_erasure(tenant, id, &erasure)?;
        }
        self.purge_votes(tenant, &erasure.scope, erasure.first_change, &votes)?;
        erasure.had_votes |= erasure.had_reviews;
        let labels = hidden.iter().flat_map(|hidden| &hidden.labels);
        erasure.had_votes |= labels.map(String::as_str).any(is_episode);
        erasure.had_votes |= self.had_support(tenant, ids())?;
        let last = purged_to + hidden.len() as u64;
        self.purge_records(tenant, id, erasure, &hidden, last)
    }

    fn put_erasure(&self, tenant: Uuid, id: Uuid, erasure: &Erasure) -> Result<(), StoreError> {
        let _guard = self.begin_last()?;
        let mut batch = WriteBatch::default();
        self.put(&mut batch, ERASURES, &erasure_key(tenant, id), erasure)?;
        self.commit(batch)
    }

    fn hidden(
        &self, tenant: Uuid, scope: &ScopePath, event_id: Uuid,
    ) -> Result<Hidden, StoreError> {
        let missing = StoreError::Inconsistent("an erased event is not in the ledger");
        let sequence = self.erased_event(tenant, event_id)?.ok_or(missing)?.sequence;
        let location = EventLocation { scope: scope.clone(), sequence };
        let stored: Option<Stored> = self.event_at(tenant, &location)?;
        // Without the event, all that it names is purged already.
        let (idempotency_key, labels) = stored.map_or((None, Vec::new()), |stored| {
            (stored.request.idempotency_key, stored.request.labels)
        });
        Ok(Hidden { event_id, sequence, idempotency_key, labels })
    }

    /// Deletes the events themselves with all else that is stored for them, and notes how
    /// far the erasure is.
    fn purge_records(
        &self, tenant: Uuid, id: Uuid, mut erasure: Erasure, hidden: &[Hidden], purged_to: u64,
    ) -> Result<bool, StoreError> {
        let _guard = self.begin_last()?;
        let sets = self.any_vector_sets()?;
        let mut batch = WriteBatch::default();
        let mut queue = Vec::new();
        let scope = &erasure.scope;
        for Hidden { event_id, sequence, idempotency_key, labels } in hidden {
            self.delete(&mut batch, EVENTS, &event_key(tenant, scope, *sequence))?;
            if let Some(key) = idempotency_key {
                let key = receipt_key(tenant, scope, key);
                let receipt: Option<Receipt> = self.get(EVENTS, &key)?;
                // Without the hash, the content cannot be guessed from it.
                if let Some(receipt) = receipt.filter(|receipt| receipt.event_id == *event_id) {
                    let receipt = Receipt { fingerprint: None, ..receipt };
                    self.put(&mut batch, EVENTS, &key, &receipt)?;
                }
            }
            queue.push(self.delete_job(&mut batch, tenant, scope, *event_id)?);
            self.delete_vectors(&mut batch, &sets, tenant, scope, *event_id)?;
            self.forget_dependents(&mut batch, tenant, scope, *event_id)?;
            self.delete_member(&mut batch, tenant, scope, labels, *event_id)?;
            self.forget_support(&mut batch, tenant, *event_id)?;
            // Only here, so that a repeated step still learns that there was a vote.
            self.forget_place(&mut batch, tenant, *event_id)?;
        }
        let more = purged_to < erasure.last_change;
        if more {
            erasure.state = ErasureState::Hidden { purged_to };
        } else {
            erasure.state = ErasureState::Purged { last_change: self.newest_change(tenant)? };
            let erasing = self.erasing(tenant, scope)?.saturating_sub(1);
            let key = erasing_key(tenant, scope);
            if erasing == 0 {
                self.delete(&mut batch, ERASURES, &key)?;
            } else {
                self.put(&mut batch, ERASURES, &key, &erasing)?;
            }
        }
        self.put(&mut batch, ERASURES, &erasure_key(tenant, id), &erasure)?;
        self.commit(batch)?;
        self.requeue(queue);
        Ok(more)
    }

    /// A worker that still has the job can then no longer finish it.
    fn delete_job(
        &self, batch: &mut WriteBatch, tenant: Uuid, scope: &ScopePath, event_id: Uuid,
    ) -> Result<QueueChange, StoreError> {
        let job = match self.job(tenant, event_id) {
            // Its entry in the queue is dropped when a worker takes it.
            Err(error) if error.is_damage() => None,
            job => job?,
        };
        let removed = job.and_then(|job| job.due());
        if let Some(due) = removed {
            self.delete(batch, JOBS, &queue_key(tenant, event_id, due))?;
        }
        self.delete(batch, JOBS, &failed_key(tenant, scope, event_id))?;
        self.delete(batch, JOBS, &job_key(tenant, event_id))?;
        Ok(QueueChange { tenant, event_id, removed, added: None })
    }
}

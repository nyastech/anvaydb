//! Puts the records of an export into a store that nobody uses yet.

use std::collections::BTreeMap;

use anvay_core::{ScopePath, Timestamp};
use rocksdb::WriteBatch;
use uuid::Uuid;

use super::{ChangeRecord, ErasureRecord, EventKeyRecord, EventRecord, Record, Section};
use crate::access::grant_key;
use crate::capture::{event_key, location_key, receipt_key};
use crate::changes::{change_key, sequence_key};
use crate::control::AccessChanges;
use crate::keys::{CHANGES, EVENTS, Key, Kind, META};
use crate::records::{Change, Event, EventLocation, Job, Receipt};
use crate::{Store, StoreError};

/// Entries and bytes in one write.
const MOST_ENTRIES: usize = 10_000;
const MOST_BYTES: usize = 8 * 1024 * 1024;
/// Each of these is also an entry of the ledger.
const MOST_GRANTS: usize = 500;

/// The newest change of each scope.
type Newest = BTreeMap<ScopePath, u64>;

/// Adds a tenant from the records of an export, which must come in its order. It writes in
/// many steps, so nobody may use the store before [`Self::finish`] has returned.
pub struct Importer<'a> {
    store: &'a Store,
    tenant: Uuid,
    now: Timestamp,
    section: Section,
    batch: WriteBatch,
    access: AccessChanges,
    grants: usize,
    /// The number of the last change.
    last: u64,
    events: Newest,
    facts: Newest,
    beliefs: Newest,
}

fn note(newest: &mut Newest, scope: &ScopePath, sequence: u64) {
    if let Some(known) = newest.get_mut(scope) {
        *known = sequence.max(*known);
    } else {
        newest.insert(scope.clone(), sequence);
    }
}

const OTHER_CHANGE: StoreError = StoreError::Inconsistent("the log has another change there");

impl<'a> Importer<'a> {
    /// # Errors
    /// Fails if the store has any tenant. Between the start of an import and the opening of its
    /// store, another one can have left a part of its own there.
    pub fn new(store: &'a Store, tenant: Uuid, now: Timestamp) -> Result<Self, StoreError> {
        if !store.tenants()?.is_empty() {
            return Err(StoreError::Inconsistent("the store is not empty"));
        }
        let mut access = AccessChanges::default();
        access.put(&Key::tenant(Kind::Tenant, tenant).into_bytes(), &true)?;
        Ok(Self {
            store,
            tenant,
            now,
            section: Section::Grants,
            batch: WriteBatch::default(),
            access,
            grants: 0,
            last: 0,
            events: Newest::new(),
            facts: Newest::new(),
            beliefs: Newest::new(),
        })
    }

    /// Adds one record.
    ///
    /// # Errors
    /// Fails if it breaks a limit, does not fit to those before, or cannot be written.
    pub fn add(&mut self, record: Record) -> Result<(), StoreError> {
        let section = record.section();
        if section < self.section {
            return Err(StoreError::Inconsistent("the records are not in order"));
        }
        if section > self.section {
            // The next ones look for these.
            self.write()?;
            self.section = section;
        }
        self.put(record)?;
        let is_full = self.batch.len() >= MOST_ENTRIES
            || self.batch.size_in_bytes() >= MOST_BYTES
            || self.grants >= MOST_GRANTS;
        if is_full { self.write() } else { Ok(()) }
    }

    fn put(&mut self, record: Record) -> Result<(), StoreError> {
        let Self { store, tenant, .. } = *self;
        match record {
            Record::Grant(grant) => {
                let key = grant_key(tenant, &grant.principal, &grant.scope, grant.action);
                self.grants += 1;
                self.access.put(&key, &grant)
            }
            Record::Change(change) => self.put_change(&change),
            Record::Erasure(erasure) => {
                let ErasureRecord { first_change, last_change, .. } = erasure;
                // Without any event, it ends before it begins.
                if first_change == 0 || last_change > self.last || first_change - 1 > last_change {
                    return Err(StoreError::Inconsistent("an erasure names no changes"));
                }
                note(&mut self.events, &erasure.scope, erasure.last_change);
                store.import_erasure(&mut self.batch, tenant, &erasure)
            }
            Record::Erased(erased) => store.import_erased(&mut self.batch, tenant, &erased),
            Record::Event(event) => self.put_event(*event),
            Record::EventKey(key) => self.put_event_key(key),
            Record::Claim(claim) => {
                self.require(claim.sequence, Change::Claim { claim_id: claim.claim_id })?;
                note(&mut self.facts, &claim.scope, claim.sequence);
                store.import_claim(&mut self.batch, tenant, &claim)
            }
            Record::Version(version) => store.import_version(&mut self.batch, tenant, &version),
            Record::FactKey(key) => store.import_fact_key(&mut self.batch, tenant, &key),
            Record::Forgotten(record) => store.import_forgotten(&mut self.batch, tenant, &record),
            Record::Belief(belief) => {
                self.require(belief.sequence, Change::Belief { belief_id: belief.belief_id })?;
                note(&mut self.beliefs, &belief.scope, belief.sequence);
                store.import_belief(&mut self.batch, tenant, &belief)
            }
            Record::Policy(policy) => store.import_policy(&mut self.batch, tenant, policy),
        }
    }

    fn put_change(&mut self, record: &ChangeRecord) -> Result<(), StoreError> {
        let ChangeRecord { sequence, change } = *record;
        if sequence != self.last + 1 {
            return Err(StoreError::Inconsistent("a change is missing from the log"));
        }
        self.last = sequence;
        self.store.put(&mut self.batch, CHANGES, &change_key(self.tenant, sequence), &change)
    }

    /// Fails unless the log has this change under this number.
    fn require(&self, sequence: u64, change: Change) -> Result<(), StoreError> {
        let logged = self.store.get(CHANGES, &change_key(self.tenant, sequence))?;
        if logged == Some(change) { Ok(()) } else { Err(OTHER_CHANGE) }
    }

    fn put_event(&mut self, record: EventRecord) -> Result<(), StoreError> {
        let Self { store, tenant, .. } = *self;
        let EventRecord { event_id, sequence, recorded_at, actor, request, vote } = record;
        request.validate()?;
        recorded_at.to_rfc3339()?;
        self.require(sequence, Change::Insert { event_id })
            .or_else(|_| self.require(sequence, Change::Replace { event_id }))?;
        if store.is_erased(tenant, event_id)? {
            return Err(StoreError::Erased);
        }
        let event = Event { event_id, sequence, recorded_at, actor, request };
        let scope = &event.request.scope;
        note(&mut self.events, scope, sequence);
        let batch = &mut self.batch;
        store.put(batch, EVENTS, &event_key(tenant, scope, sequence), &event)?;
        let location = EventLocation { scope: scope.clone(), sequence };
        store.put(batch, EVENTS, &location_key(tenant, event_id), &location)?;
        store.add_member(batch, tenant, &event)?;
        store.import_vote(batch, tenant, &event, vote.as_ref())?;
        // Done anew. The queue in memory does not need it, since the store is opened again.
        store.put_job(batch, tenant, event_id, scope, None, &Job::new(self.now)).map(|_| ())
    }

    fn put_event_key(&mut self, record: EventKeyRecord) -> Result<(), StoreError> {
        let Self { store, tenant, .. } = *self;
        let EventKeyRecord { scope, key, event_id, actor, request: fingerprint } = record;
        if !store.was_event_of(tenant, &scope, event_id)? {
            return Err(StoreError::Inconsistent("a key names no event of its scope"));
        }
        let receipt = Receipt { event_id, actor, fingerprint };
        store.put(&mut self.batch, EVENTS, &receipt_key(tenant, &scope, &key), &receipt)
    }

    fn write(&mut self) -> Result<(), StoreError> {
        let _guard = self.store.begin()?;
        if !self.access.is_empty() {
            self.grants = 0;
            self.store.commit_access(std::mem::take(&mut self.access), self.now)?;
        }
        if self.batch.is_empty() {
            return Ok(());
        }
        self.store.commit(std::mem::take(&mut self.batch))
    }

    /// Writes what is left. What the store has then is all that was added.
    ///
    /// # Errors
    /// Fails if it cannot be written.
    pub fn finish(mut self) -> Result<(), StoreError> {
        let Self { store, tenant, last, .. } = self;
        if last > 0 {
            store.put(&mut self.batch, META, &sequence_key(tenant), &last)?;
            store.mark_tenant(&mut self.batch, tenant)?;
        }
        for (scope, sequence) in &self.events {
            store.mark_scope(&mut self.batch, tenant, scope, *sequence)?;
        }
        for (scope, sequence) in &self.facts {
            store.mark_facts(&mut self.batch, tenant, scope, *sequence)?;
        }
        for (scope, sequence) in &self.beliefs {
            store.mark_beliefs(&mut self.batch, tenant, scope, *sequence)?;
        }
        self.write()
    }
}

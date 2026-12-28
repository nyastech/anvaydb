//! Everything that belongs to one tenant, as records that do not depend on how this store
//! keeps them. See `docs/decisions/0015-export-and-import.md`.

mod import;
mod record;

use anvay_core::{Grant, ScopePath};
use rocksdb::{Direction, IteratorMode, Snapshot};
use serde::de::DeserializeOwned;
use uuid::Uuid;

pub use self::import::Importer;
pub use self::record::{
    BeliefRecord, ChangeRecord, ClaimRecord, ErasedRecord, ErasureRecord, EventKeyRecord,
    EventRecord, FactKeyRecord, ForgottenRecord, PolicyRecord, Record, Section, VersionPlace,
    VersionRecord, VoteRecord,
};
use crate::access::grant_key;
use crate::capture::{event_key, location_key, receipt_key};
use crate::changes::change_key;
use crate::keys::{ACCESS, CHANGES, EVENTS, Key, Kind, first_text};
use crate::records::{Change, Event, EventLocation, Receipt, decode};
use crate::{ErasureState, Store, StoreError};

/// The length of a key that has only the kind and the tenant.
const TENANT_KEY: usize = 17;

type Each<'a> = &'a mut dyn FnMut(Record) -> Result<(), StoreError>;

/// The records of one tenant at one moment, on their way out.
pub struct Outlet<'a> {
    pub store: &'a Store,
    pub view: &'a Snapshot<'a>,
    pub tenant: Uuid,
    /// How many events the log says were stored.
    pub inserted: u64,
    /// How many events the log says were erased.
    pub removed: u64,
    /// How many events of the log are not there any more.
    pub gone: u64,
    each: Each<'a>,
}

impl Outlet<'_> {
    pub fn put(&mut self, record: Record) -> Result<(), StoreError> {
        (self.each)(record)
    }

    /// Passes each record of a kind, with its key after the tenant. One that cannot be read
    /// ends the export, which would not be whole without it.
    pub fn read<T: DeserializeOwned>(
        &mut self, family: &str, kind: Kind,
        mut each: impl FnMut(&mut Self, &[u8], T) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        let (store, view) = (self.store, self.view);
        let prefix = Key::tenant(kind, self.tenant).into_bytes();
        let start = IteratorMode::From(&prefix, Direction::Forward);
        for entry in view.iterator_cf(store.family(family)?, start) {
            let (key, value) = entry?;
            let Some(rest) = key.strip_prefix(prefix.as_slice()) else { break };
            let record = decode(&value).inspect_err(|_| {
                tracing::error!(kind = kind as u8, "a record is damaged, so nothing is exported");
            })?;
            each(self, rest, record)?;
        }
        Ok(())
    }

    /// Fails if a record is not there that another one names. An import ends with an export
    /// of what it made, so this also keeps out files that do not fit to each other.
    pub fn require(&self, family: &str, key: &[u8], what: &'static str) -> Result<(), StoreError> {
        if self.has(family, key)? { Ok(()) } else { Err(StoreError::Inconsistent(what)) }
    }

    pub fn has(&self, family: &str, key: &[u8]) -> Result<bool, StoreError> {
        Ok(self.view.get_pinned_cf(self.store.family(family)?, key)?.is_some())
    }

    /// Whether there is any key that starts so.
    pub fn has_under(&self, family: &str, prefix: &[u8]) -> Result<bool, StoreError> {
        let start = IteratorMode::From(prefix, Direction::Forward);
        let first = self.view.iterator_cf(self.store.family(family)?, start).next().transpose()?;
        Ok(first.is_some_and(|(key, _)| key.starts_with(prefix)))
    }

    fn change(&mut self, sequence: u64, change: Change) -> Result<(), StoreError> {
        let tenant = self.tenant;
        match change {
            Change::Insert { event_id } => {
                self.inserted += 1;
                self.gone += u64::from(!self.require_event(event_id, sequence)?);
            }
            Change::Replace { event_id } => {
                self.require_event(event_id, sequence)?;
            }
            Change::Remove { event_id } => {
                if self.has(EVENTS, &location_key(tenant, event_id))? {
                    return Err(StoreError::Inconsistent("a removed event is still there"));
                }
                self.require_erased(event_id, sequence)?;
                self.removed += 1;
            }
            Change::Claim { claim_id } => self.require_claim(claim_id)?,
            // Nothing is left of a belief that is gone.
            Change::Belief { .. } => {}
        }
        self.put(Record::Change(ChangeRecord { sequence, change }))
    }

    /// Fails if an event of the log is neither there nor erased. Nothing else would tell that it
    /// is lost. Nor may it be older than this change of it. Returns whether it is there.
    fn require_event(&self, event_id: Uuid, changed: u64) -> Result<bool, StoreError> {
        let Some(EventLocation { scope, sequence }) = self.location(event_id)? else {
            let is_erased = self.store.is_erased_at(self.view, self.tenant, event_id)?;
            let missing = StoreError::Inconsistent("an event is missing");
            return if is_erased { Ok(false) } else { Err(missing) };
        };
        if sequence < changed {
            return Err(StoreError::Inconsistent("an event is older than its last change"));
        }
        // Only a replacement gives an event another place. Which event really is there is checked
        // where that one is read.
        let replaced = Change::Replace { event_id };
        if sequence == changed {
            self.require_change(sequence, &[Change::Insert { event_id }, replaced])?;
        } else {
            self.require_change(sequence, &[replaced])?;
        }
        self.require(EVENTS, &event_key(self.tenant, &scope, sequence), "an event is missing")?;
        Ok(true)
    }

    pub fn location(&self, event_id: Uuid) -> Result<Option<EventLocation>, StoreError> {
        self.store.get_at(self.view, EVENTS, &location_key(self.tenant, event_id))
    }

    /// Fails unless something of this scope can rest on an event: it is there, or erased, if
    /// that is allowed.
    pub fn require_source(
        &self, scope: &ScopePath, event_id: Uuid, may_be_erased: bool,
    ) -> Result<(), StoreError> {
        let is_of_scope = if let Some(location) = self.location(event_id)? {
            location.scope == *scope
        } else {
            may_be_erased && self.erased_scope(event_id)?.is_some_and(|erased| erased == *scope)
        };
        if is_of_scope { Ok(()) } else { Err(StoreError::Inconsistent("a source is missing")) }
    }

    /// Fails unless the log has one of these changes under this number.
    pub fn require_change(&self, sequence: u64, expected: &[Change]) -> Result<(), StoreError> {
        let logged = change_key(self.tenant, sequence);
        let logged: Option<Change> = self.store.get_at(self.view, CHANGES, &logged)?;
        if logged.is_some_and(|logged| expected.contains(&logged)) {
            return Ok(());
        }
        Err(StoreError::Inconsistent("the log has another change there"))
    }

    /// Fails unless an event is where its location and the log say, and is not erased.
    fn check_event(&self, key: &[u8], event: &Event) -> Result<(), StoreError> {
        let Event { event_id, sequence, .. } = *event;
        event.check()?;
        let is_here = first_scope(key)? == (event.request.scope.clone(), &sequence.to_be_bytes());
        let location = self.location(event_id)?;
        let is_located =
            location.is_some_and(|at| at.sequence == sequence && at.scope == event.request.scope);
        if !is_here || !is_located || self.store.is_erased_at(self.view, self.tenant, event_id)? {
            return Err(StoreError::Inconsistent("an event is erased or in a wrong place"));
        }
        self.require_change(sequence, &[Change::Insert { event_id }, Change::Replace { event_id }])
    }

    /// Fails if the key of an event is lost or is not for its request, since a repeated request
    /// would then be stored again or refused.
    fn require_event_key(&self, event: &Event) -> Result<(), StoreError> {
        let Some(key) = &event.request.idempotency_key else { return Ok(()) };
        let key = receipt_key(self.tenant, &event.request.scope, key);
        let receipt: Option<Receipt> = self.store.get_at(self.view, EVENTS, &key)?;
        let receipt = receipt
            .filter(|receipt| (receipt.event_id, &receipt.actor) == (event.event_id, &event.actor));
        let known = receipt.and_then(|receipt| receipt.fingerprint);
        let known = known.ok_or(StoreError::Inconsistent("the key of an event is missing"))?;
        if known == event.request.fingerprint()? || self.has_other_request(event)? {
            return Ok(());
        }
        Err(StoreError::Inconsistent("the key of an event is for another request"))
    }

    /// Whether an event is not what its caller sent: it approves a policy, or was replaced.
    fn has_other_request(&self, event: &Event) -> Result<bool, StoreError> {
        Ok(self.is_replaced(event.sequence)? || self.is_approval(event.event_id)?)
    }

    /// Whether the log has a replacement under this number.
    pub fn is_replaced(&self, sequence: u64) -> Result<bool, StoreError> {
        let logged = change_key(self.tenant, sequence);
        let logged: Option<Change> = self.store.get_at(self.view, CHANGES, &logged)?;
        Ok(matches!(logged, Some(Change::Replace { .. })))
    }

    fn events(&mut self) -> Result<(), StoreError> {
        let (mut events, mut keys) = (0_u64, 0_u64);
        self.read(EVENTS, Kind::Event, |out, key, event: Event| {
            events += 1;
            keys += u64::from(event.request.idempotency_key.is_some());
            out.check_event(key, &event)?;
            out.require_event_key(&event)?;
            let vote = out.vote_of(&event)?;
            let Event { event_id, sequence, recorded_at, actor, request } = event;
            let record = EventRecord { event_id, sequence, recorded_at, actor, request, vote };
            out.put(Record::Event(Box::new(record)))
        })?;
        // Each was stored once, whatever happened to it since.
        if self.inserted != events + self.gone {
            return Err(StoreError::Inconsistent("the events are not those of the log"));
        }
        self.read(EVENTS, Kind::Receipt, |out, key, receipt: Receipt| {
            let (scope, rest) = first_scope(key)?;
            let key = last_text(rest)?;
            let Receipt { event_id, actor, fingerprint } = receipt;
            out.require_source(&scope, event_id, true)?;
            // An erasure cannot find the key of an event that was damaged. Its hash would let
            // others guess what was erased.
            let is_erased = out.store.is_erased_at(out.view, out.tenant, event_id)?;
            let request = fingerprint.filter(|_| !is_erased);
            keys = keys.wrapping_sub(u64::from(!is_erased));
            out.put(Record::EventKey(EventKeyRecord { scope, key, event_id, actor, request }))
        })?;
        // Each event has its own, so any more are of no request.
        if keys == 0 { Ok(()) } else { Err(StoreError::Inconsistent("a key is of no request")) }
    }

    fn all(&mut self) -> Result<(), StoreError> {
        self.read(ACCESS, Kind::Grant, |out, key, grant: Grant| {
            let expected = grant_key(out.tenant, &grant.principal, &grant.scope, grant.action);
            require_key(key, &expected)?;
            out.put(Record::Grant(grant))
        })?;
        let newest = self.store.newest_change(self.tenant)?;
        let mut last: u64 = 0;
        self.read(CHANGES, Kind::Change, |out, key, change| {
            last += 1;
            if key.first_chunk() != Some(&last.to_be_bytes()) {
                return Err(StoreError::Inconsistent("a change is missing from the log"));
            }
            out.change(last, change)
        })?;
        if last != newest {
            return Err(StoreError::Inconsistent("the newest changes are missing from the log"));
        }
        self.erasures()?;
        self.events()?;
        self.facts()?;
        self.beliefs()
    }
}

/// Fails if what follows the tenant in the key of a record is not what it should be. An import
/// makes the key from the record, so it would come to be somewhere else.
pub fn require_key(key: &[u8], expected: &[u8]) -> Result<(), StoreError> {
    if expected.get(TENANT_KEY..) == Some(key) {
        return Ok(());
    }
    Err(StoreError::Inconsistent("a record is in the place of another"))
}

/// The scope that a key starts with after its tenant, and what follows.
pub fn first_scope(key: &[u8]) -> Result<(ScopePath, &[u8]), StoreError> {
    let (scope, rest) = first_text(key).ok_or(StoreError::Corrupt)?;
    let scope = std::str::from_utf8(scope).map_err(|_| StoreError::Corrupt)?;
    Ok((ScopePath::parse(scope).map_err(|_| StoreError::Corrupt)?, rest))
}

/// The text that is all that is left of a key.
pub fn last_text(key: &[u8]) -> Result<String, StoreError> {
    let (text, rest) = first_text(key).ok_or(StoreError::Corrupt)?;
    let text = std::str::from_utf8(text).ok().filter(|_| rest.is_empty());
    text.map(str::to_owned).ok_or(StoreError::Corrupt)
}

impl Store {
    /// Passes all that a tenant has to `each`, in the order of [`Section::ALL`], except
    /// credentials, which are never exported, and what can be made again: background work,
    /// indexes and vectors. First it deletes what erasures have only hidden so far.
    ///
    /// # Errors
    /// Fails if `each` does, or anything is missing or cannot be read. Then what was passed
    /// is not everything.
    pub fn export(
        &self, tenant: Uuid, mut each: impl FnMut(Record) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        if !self.tenants()?.contains(&tenant) {
            return Err(StoreError::Inconsistent("there is no such tenant"));
        }
        self.purge_hidden(tenant)?;
        self.require_all_listed(tenant)?;
        let view = self.snapshot();
        Outlet {
            store: self,
            view: &view,
            tenant,
            inserted: 0,
            removed: 0,
            gone: 0,
            each: &mut each,
        }
        .all()
    }

    fn purge_hidden(&self, tenant: Uuid) -> Result<(), StoreError> {
        // Whose it is cannot be told.
        if !self.damaged_erasures()?.is_empty() {
            return Err(StoreError::Inconsistent("an erasure cannot be read"));
        }
        for unfinished in self.unfinished_erasures()? {
            let is_hidden = matches!(unfinished.erasure.state, ErasureState::Hidden { .. });
            if unfinished.tenant == tenant && is_hidden {
                while self.purge_step(tenant, unfinished.id)? {}
            }
        }
        Ok(())
    }

    /// What damage kept from being listed after an upgrade cannot be exported.
    fn require_all_listed(&self, tenant: Uuid) -> Result<(), StoreError> {
        if self.are_facts_listed(tenant)? && self.are_reviews_listed(tenant)? {
            return Ok(());
        }
        Err(StoreError::Inconsistent("not all facts and reviews of an earlier version are listed"))
    }

    /// Whether there is any key of this kind for the tenant.
    pub(crate) fn has_any(
        &self, family: &str, kind: Kind, tenant: Uuid,
    ) -> Result<bool, StoreError> {
        let prefix = Key::tenant(kind, tenant).into_bytes();
        let start = IteratorMode::From(&prefix, Direction::Forward);
        let first = self.db.iterator_cf(self.family(family)?, start).next().transpose()?;
        Ok(first.is_some_and(|(key, _)| key.starts_with(&prefix)))
    }
}

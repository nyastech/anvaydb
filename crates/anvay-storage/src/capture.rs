use anvay_core::{Action, CaptureRequest, Fingerprint, Review, ScopePath, Timestamp};
use rocksdb::{Snapshot, WriteBatch};
use serde::de::DeserializeOwned;
use uuid::Uuid;

use crate::changes::sequence_key;
use crate::keys::{EVENTS, Key, Kind};
use crate::queue::QueueChange;
use crate::records::{Change, Event, EventLocation, EventText, Job, Receipt};
use crate::{Identity, Store, StoreError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Captured {
    pub event_id: Uuid,
    /// True when an earlier identical request already stored this event.
    pub replayed: bool,
    /// Whether a review in it has a vote that can count. One that an earlier version stored
    /// may still wait for it, or have got one that does not.
    pub counted: bool,
}

pub fn event_key(tenant: Uuid, scope: &ScopePath, sequence: u64) -> Vec<u8> {
    Key::tenant(Kind::Event, tenant).text(scope.as_str()).number(sequence).into_bytes()
}

pub fn location_key(tenant: Uuid, event_id: Uuid) -> Vec<u8> {
    Key::tenant(Kind::EventById, tenant).fixed(event_id.as_bytes()).into_bytes()
}

pub fn receipt_key(tenant: Uuid, scope: &ScopePath, key: &str) -> Vec<u8> {
    Key::tenant(Kind::Receipt, tenant).text(scope.as_str()).text(key).into_bytes()
}

impl Store {
    /// Stores the event, receipt, job and index change in one synced batch.
    /// `Ok` means all of them are durable.
    ///
    /// # Errors
    /// Fails without storing anything when the request is invalid, denied or
    /// reuses a key with a different payload or one another actor used. After a storage failure the
    /// outcome is unknown; retry with the same key once the store reopens.
    pub fn capture(
        &self, identity: &Identity, request: &CaptureRequest, clock: impl FnOnce() -> Timestamp,
    ) -> Result<Captured, StoreError> {
        request.validate()?;
        let fingerprint = request.fingerprint()?;
        let _guard = self.begin()?;
        // Read after any wait for the lock, so access that expired meanwhile is denied.
        let now = clock();
        now.to_rfc3339().map_err(|_| StoreError::Inconsistent("the clock is out of range"))?;
        self.check_access(identity, &request.scope, Action::Capture, || now)?;
        let tenant = identity.tenant();
        if let Some(event_id) = self.replay(identity, request, fingerprint)? {
            self.confirm_durable()?;
            let counted = self.has_vote(tenant, &request.scope, event_id)?;
            return Ok(Captured { event_id, replayed: true, counted });
        }
        // One that cannot count is no reason to refuse the event.
        let review = Review::read(request, identity.principal()).unwrap_or_default();
        let is_new = review.as_ref().map(|new| self.is_new_belief(tenant, &request.scope, new));
        let is_new = is_new.transpose()?.unwrap_or(false);
        let (mut batch, aboard) = self.board(now);
        let last = self.advance(&mut batch, &sequence_key(tenant), 1 + u64::from(is_new))?;
        let event = Event {
            event_id: Uuid::now_v7(),
            sequence: last - u64::from(is_new),
            recorded_at: now,
            actor: identity.principal().clone(),
            request: request.clone(),
        };
        let counted = review.is_some();
        let queued = self.add_event(&mut batch, tenant, &event, fingerprint)?;
        if let Some(review) = review {
            self.add_vote(&mut batch, tenant, &event, &review, false, is_new.then_some(last))?;
        }
        self.commit(batch)?;
        self.requeue([queued]);
        self.arrive(aboard);
        Ok(Captured { event_id: event.event_id, replayed: false, counted })
    }

    fn replay(
        &self, identity: &Identity, request: &CaptureRequest, fingerprint: Fingerprint,
    ) -> Result<Option<Uuid>, StoreError> {
        let Some(key) = &request.idempotency_key else { return Ok(None) };
        match self.get::<Receipt>(EVENTS, &receipt_key(identity.tenant(), &request.scope, key))? {
            None => Ok(None),
            // Replaying would report success for an event this actor never sent.
            Some(receipt) if receipt.actor != *identity.principal() => Err(StoreError::KeyTaken),
            Some(receipt) if self.is_erased(identity.tenant(), receipt.event_id)? => {
                Err(StoreError::Erased)
            }
            Some(receipt) if receipt.fingerprint == Some(fingerprint) => Ok(Some(receipt.event_id)),
            Some(receipt) => {
                Err(StoreError::PayloadMismatch { existing_event_id: receipt.event_id })
            }
        }
    }

    pub(crate) fn add_event(
        &self, batch: &mut WriteBatch, tenant: Uuid, event: &Event, fingerprint: Fingerprint,
    ) -> Result<QueueChange, StoreError> {
        let Event { event_id, sequence, .. } = *event;
        let scope = &event.request.scope;
        self.put(batch, EVENTS, &event_key(tenant, scope, sequence), event)?;
        let location = EventLocation { scope: scope.clone(), sequence };
        self.put(batch, EVENTS, &location_key(tenant, event_id), &location)?;
        if let Some(key) = &event.request.idempotency_key {
            let actor = event.actor.clone();
            let receipt = Receipt { event_id, actor, fingerprint: Some(fingerprint) };
            self.put(batch, EVENTS, &receipt_key(tenant, scope, key), &receipt)?;
        }
        self.mark_scope(batch, tenant, scope, sequence)?;
        self.log_change(batch, tenant, sequence, Change::Insert { event_id })?;
        self.add_member(batch, tenant, event)?;
        self.put_job(batch, tenant, event_id, scope, None, &Job::new(event.recorded_at))
    }

    pub(crate) fn location(
        &self, tenant: Uuid, event_id: Uuid,
    ) -> Result<Option<EventLocation>, StoreError> {
        self.get(EVENTS, &location_key(tenant, event_id))
    }

    pub(crate) fn event_at<T: DeserializeOwned>(
        &self, tenant: Uuid, location: &EventLocation,
    ) -> Result<Option<T>, StoreError> {
        self.get(EVENTS, &event_key(tenant, &location.scope, location.sequence))
    }

    pub(crate) fn event_in(
        &self, view: &Snapshot<'_>, tenant: Uuid, event_id: Uuid,
    ) -> Result<Option<Event>, StoreError> {
        let location = self.get_at(view, EVENTS, &location_key(tenant, event_id))?;
        let Some(EventLocation { scope, sequence }) = location else { return Ok(None) };
        self.get_at(view, EVENTS, &event_key(tenant, &scope, sequence))
    }

    /// Returns `None` both when the event does not exist and when the caller
    /// may not see it, so the two cannot be told apart.
    ///
    /// # Errors
    /// Fails only when a record cannot be read.
    pub fn event(
        &self, identity: &Identity, event_id: Uuid, clock: impl FnOnce() -> Timestamp,
    ) -> Result<Option<Event>, StoreError> {
        self.read_event(identity, event_id, clock)
    }

    /// Like [`Self::event`], without decoding the content.
    ///
    /// # Errors
    /// Fails only when a record cannot be read.
    pub fn event_text(
        &self, identity: &Identity, event_id: Uuid, clock: impl FnOnce() -> Timestamp,
    ) -> Result<Option<EventText>, StoreError> {
        self.read_event(identity, event_id, clock)
    }

    /// Like [`Self::event_text`], for a caller who may also capture in the event's scope.
    /// Both are checked at the same moment.
    ///
    /// # Errors
    /// Returns [`StoreError::Denied`] if the caller may look up the event but not capture.
    pub fn event_text_to_capture(
        &self, identity: &Identity, event_id: Uuid, clock: impl FnOnce() -> Timestamp,
    ) -> Result<Option<EventText>, StoreError> {
        let view = self.snapshot();
        let now = clock();
        let tenant = identity.tenant();
        let location = self.get_at(&view, EVENTS, &location_key(tenant, event_id))?;
        let Some(EventLocation { scope, sequence }) = location else { return Ok(None) };
        match self.check_access_at(&view, identity, &scope, Action::Lookup, || now) {
            Err(StoreError::Denied) => return Ok(None),
            allowed => allowed?,
        }
        self.check_access_at(&view, identity, &scope, Action::Capture, || now)?;
        self.get_at(&view, EVENTS, &event_key(tenant, &scope, sequence))
    }

    fn read_event<T: DeserializeOwned>(
        &self, identity: &Identity, event_id: Uuid, clock: impl FnOnce() -> Timestamp,
    ) -> Result<Option<T>, StoreError> {
        let location = self.permitted(identity, event_id, Action::Lookup, clock)?;
        let Some(location) = location else { return Ok(None) };
        self.event_at(identity.tenant(), &location)
    }
}

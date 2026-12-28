//! Facts, their corrections, and questions about them. See
//! `docs/decisions/0009-facts-and-time.md`.

mod history;
mod listing;
mod portable;
mod purge;
mod read;

use anvay_core::{
    Action, Basis, Cardinality, Claim, Correction, Fingerprint, InvalidInput, Outcome, Principal,
    ScopePath, Span, Timestamp, Version, check_value, conflicts, correct, normalize,
};
use rocksdb::WriteBatch;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

pub use self::read::{Answer, ClaimState, ClaimText, Question, Recalled};
use crate::changes::sequence_key;
use crate::keys::{KNOWLEDGE, Key, Kind};
use crate::records::Change as LogEntry;
use crate::{Identity, Store, StoreError};

/// Verified versions of one claim that can be known at once. Every change reads
/// them all.
const MAX_VERIFIED: usize = 200;
/// Of unverified ones, the newest are kept as known.
const MAX_UNVERIFIED: usize = 50;
const MAX_KEY_BYTES: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    /// Adds a value where the claim has none that it would contradict. The first
    /// verified one decides the cardinality. For an unverified one it is ignored.
    Record { value: Value, valid: Span, verified: bool, cardinality: Cardinality },
    /// Replaces what is known for a span of valid time.
    Correct {
        correction: Correction,
        /// The revision of the claim that the caller saw.
        based_on: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FactRequest {
    pub scope: ScopePath,
    pub claim: Claim,
    pub change: Change,
    pub sources: Vec<Uuid>,
    pub reason: Option<String>,
    /// Without a key, a repeated request is a new one.
    pub idempotency_key: Option<String>,
}

/// What a change did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recorded {
    pub claim_id: Uuid,
    /// Rises by one with every change of the verified values. Nothing for an
    /// unverified value, which leaves them as they are.
    pub revision: Option<u64>,
    /// From when on the change is known.
    pub recorded_at: Timestamp,
    /// True when an earlier identical request already made the change.
    #[serde(skip)]
    pub replayed: bool,
}

/// The present state of a claim, besides its versions.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Head {
    claim: Claim,
    /// Nothing until there is a verified value.
    cardinality: Option<Cardinality>,
    /// Of the verified values.
    revision: u64,
    /// The number of its latest entry in the change log.
    sequence: u64,
    /// The same for the latest change of a verified value or erasure of any, or 0.
    verified_sequence: u64,
    /// When it first and last changed.
    created_at: Timestamp,
    recorded_at: Timestamp,
}

impl Head {
    fn after(
        old: Option<Self>, last_revision: u64, claim: &Claim, change: &Change, sequence: u64,
        now: Timestamp,
    ) -> Self {
        let created_at = old.as_ref().map_or(now, |old| old.created_at);
        let (cardinality, revision, verified_sequence) = old
            .map_or((None, last_revision, 0), |old| {
                (old.cardinality, old.revision, old.verified_sequence)
            });
        let cardinality = match change {
            Change::Record { verified: true, cardinality, .. } => Some(*cardinality),
            Change::Record { .. } => cardinality,
            // Without one, the value that had decided it is erased.
            Change::Correct { .. } => cardinality.or(Some(Cardinality::One)),
        };
        let revision = revision + u64::from(change.is_verified());
        let verified_sequence = if change.is_verified() { sequence } else { verified_sequence };
        let (claim, recorded_at) = (claim.clone(), now);
        Self { claim, cardinality, revision, sequence, verified_sequence, created_at, recorded_at }
    }
}

#[derive(Serialize, Deserialize)]
struct Place {
    scope: ScopePath,
    subject: String,
    predicate: String,
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    actor: Principal,
    /// Nothing once all that the request rested on is erased.
    fingerprint: Option<Fingerprint>,
    recorded: Recorded,
    /// Older versions did not store them.
    #[serde(default)]
    sources: Vec<Uuid>,
}

/// The tenant and scope that a call may touch.
#[derive(Clone, Copy)]
struct Space<'a> {
    tenant: Uuid,
    scope: &'a ScopePath,
}

impl Space<'_> {
    fn key(self, kind: Kind) -> Key {
        Key::tenant(kind, self.tenant).text(self.scope.as_str())
    }

    fn claims(self, subject: &str) -> Key {
        self.key(Kind::Claim).text(subject)
    }

    fn head(self, subject: &str, predicate: &str, claim_id: Uuid) -> Vec<u8> {
        self.claims(subject).text(predicate).fixed(claim_id.as_bytes()).into_bytes()
    }

    fn versions(self, kind: Kind, claim_id: Uuid) -> Key {
        self.key(kind).fixed(claim_id.as_bytes())
    }

    fn receipt(self, key: &str) -> Vec<u8> {
        self.key(Kind::FactReceipt).text(key).into_bytes()
    }
}

fn place_key(tenant: Uuid, claim_id: Uuid) -> Vec<u8> {
    Key::tenant(Kind::ClaimPlace, tenant).fixed(claim_id.as_bytes()).into_bytes()
}

impl FactRequest {
    fn validate(&self) -> Result<(), InvalidInput> {
        self.claim.validate()?;
        let (valid, values) = match &self.change {
            Change::Record { value, valid, .. } => (valid, [Some(value), None]),
            Change::Correct { based_on: 0, .. } => {
                let reason = "must be a revision that the claim has had";
                return Err(InvalidInput::new("based_on", reason));
            }
            Change::Correct { correction, .. } => {
                let Correction { value, valid, replaces } = correction;
                (valid, [value.as_ref(), replaces.as_ref()])
            }
        };
        valid.validate()?;
        values.into_iter().flatten().try_for_each(check_value)?;
        if self.idempotency_key.as_ref().is_some_and(|k| k.is_empty() || k.len() > MAX_KEY_BYTES) {
            return Err(InvalidInput::new("idempotency_key", "must be 1 to 256 bytes"));
        }
        Ok(())
    }

    fn normalized(&self) -> Self {
        let mut request = self.clone();
        match &mut request.change {
            Change::Record { value, .. } => *value = normalize(value.take()),
            Change::Correct { correction, .. } => {
                let values = [&mut correction.value, &mut correction.replaces];
                for value in values.into_iter().flatten() {
                    *value = normalize(value.take());
                }
            }
        }
        request
    }

    const fn action(&self) -> Action {
        if self.change.is_verified() { Action::Decide } else { Action::Assert }
    }
}

/// What an unverified value takes the place of: the same said before by the same
/// author, or else the oldest one if there are too many.
fn superseded(known: &[Version], new: &Version) -> Option<usize> {
    let same = |old: &Version| {
        !old.verified
            && (&old.value, &old.valid, &old.basis.actor)
                == (&new.value, &new.valid, &new.basis.actor)
    };
    let full = known.iter().filter(|version| !version.verified).count() >= MAX_UNVERIFIED;
    let oldest = || known.iter().position(|version| !version.verified).filter(|_| full);
    known.iter().position(same).or_else(oldest)
}

impl Change {
    /// Whether it changes verified values.
    const fn is_verified(&self) -> bool {
        !matches!(self, Self::Record { verified: false, .. })
    }

    /// What becomes of the versions known until `now`.
    fn apply(
        &self, head: Option<&Head>, known: &[Version], basis: &Basis, now: Timestamp,
    ) -> Result<Outcome, StoreError> {
        let revision = head.map_or(0, |head| head.revision);
        match self {
            Self::Record { value, valid, verified, cardinality } => {
                let present = head.and_then(|head| head.cardinality);
                if *verified && present.is_some_and(|present| present != *cardinality) {
                    let reason = "differs from that of the claim";
                    return Err(InvalidInput::new("cardinality", reason).into());
                }
                if *verified && conflicts(known, *cardinality, value, valid) {
                    return Err(StoreError::FactConflict { revision });
                }
                let recorded = Span { from: now, to: None };
                let (value, valid, basis) = (value.clone(), *valid, basis.clone());
                let verified = *verified;
                let version = Version { value, valid, recorded, verified, basis, closed_by: None };
                let closed = if verified { None } else { superseded(known, &version) };
                Ok(Outcome { closed: closed.into_iter().collect(), added: vec![version] })
            }
            Self::Correct { correction, based_on } => {
                let Some(head) = head.filter(|head| head.revision == *based_on) else {
                    return Err(StoreError::FactChanged { revision });
                };
                if (head.cardinality == Some(Cardinality::Many)) != correction.replaces.is_some() {
                    let reason = "is needed exactly when the claim has many values";
                    return Err(InvalidInput::new("replaces", reason).into());
                }
                let needed = correction.value.is_none() || correction.replaces.is_some();
                if needed && !correction.replaces_any(known) {
                    let reason = "has no such value to replace or withdraw";
                    return Err(InvalidInput::new("valid", reason).into());
                }
                Ok(correct(known, correction, basis, now))
            }
        }
    }
}

impl Store {
    /// Changes one claim, with its receipt and index change, in one synced batch.
    ///
    /// # Errors
    /// Fails without storing anything when the request is invalid, denied, reuses
    /// a key, contradicts a verified value or is based on an older revision. After
    /// a storage failure the outcome is unknown, as with [`Self::capture`].
    pub fn change_fact(
        &self, identity: &Identity, request: &FactRequest, clock: impl FnOnce() -> Timestamp,
    ) -> Result<Recorded, StoreError> {
        request.validate()?;
        let request = &request.normalized();
        let actor = identity.principal().clone();
        let basis =
            Basis { actor, sources: request.sources.clone(), reason: request.reason.clone() };
        basis.validate()?;
        let fingerprint = Fingerprint::of(request)?;
        let space = Space { tenant: identity.tenant(), scope: &request.scope };
        let _guard = self.begin()?;
        let now = clock();
        now.to_rfc3339().map_err(|_| StoreError::Inconsistent("the clock is out of range"))?;
        self.check_access(identity, &request.scope, request.action(), || now)?;
        if let Some(recorded) = self.replay_fact(space, &basis.actor, request, fingerprint)? {
            self.confirm_durable()?;
            return Ok(recorded);
        }
        self.check_sources(identity, request, now)?;
        self.hide_erased_values(space.tenant, request)?;
        let mut batch = WriteBatch::default();
        let sequence = self.advance(&mut batch, &sequence_key(space.tenant), 1)?;
        let recorded = self.write_claim(&mut batch, space, request, &basis, (sequence, now))?;
        if let Some(key) = &request.idempotency_key {
            let (actor, sources) = (basis.actor, basis.sources);
            let receipt = Receipt { actor, fingerprint: Some(fingerprint), recorded, sources };
            self.put(&mut batch, KNOWLEDGE, &space.receipt(key), &receipt)?;
        }
        let key = request.idempotency_key.as_deref();
        self.list_sources(&mut batch, space, &request.sources, recorded.claim_id, key)?;
        self.commit(batch)?;
        Ok(recorded)
    }

    /// What is hidden must not contradict a change that is about to be made. The caller
    /// must hold the coordinator lock.
    pub(crate) fn hide_erased_values(
        &self, tenant: Uuid, request: &FactRequest,
    ) -> Result<(), StoreError> {
        let space = Space { tenant, scope: &request.scope };
        if self.erasing(tenant, space.scope)? > 0 {
            self.purge_known(space, request.claim.id(space.scope))?;
        }
        Ok(())
    }

    /// Adds a fact without a key to a batch that also has its sources. The caller must
    /// hold the coordinator lock, and have checked access and reserved the change.
    pub(crate) fn add_fact(
        &self, batch: &mut WriteBatch, tenant: Uuid, request: &FactRequest, actor: &Principal,
        change: (u64, Timestamp),
    ) -> Result<Recorded, StoreError> {
        request.validate()?;
        let request = &request.normalized();
        let (sources, reason) = (request.sources.clone(), request.reason.clone());
        let basis = Basis { actor: actor.clone(), sources, reason };
        basis.validate()?;
        let space = Space { tenant, scope: &request.scope };
        let recorded = self.write_claim(batch, space, request, &basis, change)?;
        self.list_sources(batch, space, &request.sources, recorded.claim_id, None)?;
        Ok(recorded)
    }

    fn replay_fact(
        &self, space: Space<'_>, actor: &Principal, request: &FactRequest, fingerprint: Fingerprint,
    ) -> Result<Option<Recorded>, StoreError> {
        let Some(key) = &request.idempotency_key else { return Ok(None) };
        match self.get::<Receipt>(KNOWLEDGE, &space.receipt(key))? {
            None => Ok(None),
            Some(receipt) if receipt.actor != *actor => Err(StoreError::KeyTaken),
            Some(receipt) if self.is_receipt_erased(space.tenant, &receipt)? => {
                Err(StoreError::Erased)
            }
            Some(receipt) if receipt.fingerprint != Some(fingerprint) => {
                Err(StoreError::FactKeyReused)
            }
            Some(receipt) => Ok(Some(Recorded { replayed: true, ..receipt.recorded })),
        }
    }

    /// The same error for every source that cannot be used, so that it does not
    /// tell which exist.
    fn check_sources(
        &self, identity: &Identity, request: &FactRequest, now: Timestamp,
    ) -> Result<(), StoreError> {
        for source in &request.sources {
            let location = self.permitted(identity, *source, Action::Lookup, || now)?;
            if location.is_none_or(|location| location.scope != request.scope) {
                let reason = "must be events of this scope that you may look up";
                return Err(InvalidInput::new("sources", reason).into());
            }
        }
        Ok(())
    }

    /// The versions known now with their places, oldest first.
    fn known(&self, space: Space<'_>, claim_id: Uuid) -> Result<Vec<(u64, Version)>, StoreError> {
        let prefix = space.versions(Kind::Known, claim_id).into_bytes();
        let stored: Vec<(Box<[u8]>, Version)> = self.scan(KNOWLEDGE, &prefix)?;
        let mut known = Vec::with_capacity(stored.len());
        for (key, version) in stored {
            let place = key.last_chunk().ok_or(StoreError::Corrupt)?;
            known.push((u64::from_be_bytes(*place), version));
        }
        known.sort_by_key(|(_, version)| version.recorded.from);
        Ok(known)
    }

    /// Takes the places of closed versions first, then the lowest free ones. New
    /// keys each time would leave a trail of deleted ones, which reading a claim
    /// that changes often would have to skip.
    fn put_known(
        &self, batch: &mut WriteBatch, known: &Key, places: &[u64], freed: Vec<u64>,
        added: &[Version],
    ) -> Result<(), StoreError> {
        let mut freed = freed.into_iter();
        let mut unused = (0..).filter(|place| !places.contains(place));
        for version in added {
            let place = freed.next().or_else(|| unused.next()).ok_or(StoreError::Corrupt)?;
            self.put(batch, KNOWLEDGE, &known.clone().number(place).into_bytes(), version)?;
        }
        freed.try_for_each(|place| {
            self.delete(batch, KNOWLEDGE, &known.clone().number(place).into_bytes())
        })
    }

    fn write_claim(
        &self, batch: &mut WriteBatch, space: Space<'_>, request: &FactRequest, basis: &Basis,
        (sequence, now): (u64, Timestamp),
    ) -> Result<Recorded, StoreError> {
        let FactRequest { claim, change, .. } = request;
        let claim_id = claim.id(space.scope);
        let key = space.head(&claim.subject, &claim.predicate, claim_id);
        let head: Option<Head> = self.get(KNOWLEDGE, &key)?;
        let known = self.known(space, claim_id)?;
        let (places, versions): (Vec<_>, Vec<_>) = known.into_iter().unzip();
        // The clock may have been set back.
        let earliest = head.as_ref().map(|head| head.recorded_at.as_micros() + 1);
        let now = now.max(earliest.map_or(now, Timestamp::from_micros));
        // It could be stored, but never be shown.
        now.to_rfc3339().map_err(|_| StoreError::Inconsistent("no later time can be recorded"))?;
        let Outcome { closed, added } = change.apply(head.as_ref(), &versions, basis, now)?;
        let mut verified = versions.iter().filter(|version| version.verified).count();
        verified += added.iter().filter(|version| version.verified).count();
        let mut freed = Vec::new();
        for (ordinal, position) in (0..).zip(closed) {
            let (Some(place), Some(version)) = (places.get(position), versions.get(position))
            else {
                return Err(StoreError::Corrupt);
            };
            verified -= usize::from(version.verified);
            freed.push(*place);
            let recorded = Span { to: Some(now), ..version.recorded };
            let closed = Version { recorded, closed_by: Some(basis.clone()), ..version.clone() };
            self.put_closed(batch, space, claim_id, (sequence, ordinal), &closed)?;
        }
        if verified > MAX_VERIFIED {
            return Err(InvalidInput::new("valid", "the claim has too many spans").into());
        }
        self.put_known(batch, &space.versions(Kind::Known, claim_id), &places, freed, &added)?;
        let last_revision = if head.is_none() {
            self.get(KNOWLEDGE, &purge::last_revision_key(space.tenant, claim_id))?.unwrap_or(0)
        } else {
            0
        };
        let head = Head::after(head, last_revision, claim, change, sequence, now);
        self.put_head(batch, space, claim_id, &head)?;
        let revision = change.is_verified().then_some(head.revision);
        Ok(Recorded { claim_id, revision, recorded_at: now, replayed: false })
    }

    /// The head of a claim, with all that must change along with it.
    fn put_head(
        &self, batch: &mut WriteBatch, space: Space<'_>, claim_id: Uuid, head: &Head,
    ) -> Result<(), StoreError> {
        let Head { claim: Claim { subject, predicate, .. }, sequence, .. } = head;
        self.put(batch, KNOWLEDGE, &space.head(subject, predicate, claim_id), head)?;
        let (scope, subject, predicate) = (space.scope.clone(), subject.clone(), predicate.clone());
        let place = Place { scope, subject, predicate };
        self.put(batch, KNOWLEDGE, &place_key(space.tenant, claim_id), &place)?;
        self.put(batch, KNOWLEDGE, &space.key(Kind::NewestFactInScope).into_bytes(), sequence)?;
        self.log_change(batch, space.tenant, *sequence, LogEntry::Claim { claim_id })
    }
}

//! Facts, their corrections, and questions about them. See
//! `docs/decisions/0009-facts-and-time.md`.

use std::collections::{BTreeMap, BTreeSet};

use anvay_core::{
    Action, Basis, Cardinality, Claim, Correction, Fingerprint, InvalidInput, Outcome, Principal,
    ScopePath, Span, Timestamp, Version, check_value, conflicts, correct,
};
use rocksdb::{Direction, IteratorMode, Snapshot, WriteBatch};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::changes::sequence_key;
use crate::keys::{KNOWLEDGE, Key, Kind};
use crate::records::{Change as LogEntry, decode};
use crate::{Identity, Store, StoreError};

/// Versions of one claim that can be known at once. Every change reads them all.
const MAX_KNOWN: usize = 1_000;
const MAX_KEY_BYTES: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    /// Adds a value where the claim has none that it would contradict.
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
    /// Rises by one with every change of the claim.
    pub revision: u64,
    /// From when on the change is known.
    pub recorded_at: Timestamp,
    /// True when an earlier identical request already made the change.
    #[serde(skip)]
    pub replayed: bool,
}

#[derive(Debug, Clone)]
pub struct Question {
    pub subject: String,
    pub predicate: Option<String>,
    /// Those given must match. Others may exist.
    pub qualifiers: BTreeMap<String, String>,
    /// Now, unless given.
    pub valid_at: Option<Timestamp>,
    /// All that is known, unless given.
    pub known_at: Option<Timestamp>,
    /// The most claims to return.
    pub limit: usize,
}

/// A claim, and those of its versions that answer the question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimState {
    pub claim_id: Uuid,
    pub claim: Claim,
    pub cardinality: Cardinality,
    /// The present one, also when asking about the past.
    pub revision: u64,
    pub versions: Vec<Version>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub claims: Vec<ClaimState>,
    /// The limit left out further claims.
    pub more: bool,
}

/// A claim as the search index sees it. It checks no access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimText {
    pub scope: ScopePath,
    /// The number of its latest entry in the change log.
    pub sequence: u64,
    pub recorded_at: Timestamp,
    pub text: String,
}

/// The present state of a claim, besides its versions.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Head {
    claim: Claim,
    cardinality: Cardinality,
    revision: u64,
    /// The number of its latest entry in the change log.
    sequence: u64,
    recorded_at: Timestamp,
}

#[derive(Serialize, Deserialize)]
struct Place {
    scope: ScopePath,
    subject: String,
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    actor: Principal,
    fingerprint: Fingerprint,
    recorded: Recorded,
}

/// The tenant and scope that a call may touch.
#[derive(Clone, Copy)]
struct Space<'a> {
    tenant: Uuid,
    scope: &'a ScopePath,
}

/// Keeps times before 1970 in order too.
const fn ordered(moment: Timestamp) -> u64 {
    moment.as_micros().cast_unsigned() ^ (1 << 63)
}

impl Space<'_> {
    fn key(self, kind: Kind) -> Key {
        Key::tenant(kind, self.tenant).text(self.scope.as_str())
    }

    fn claims(self, subject: &str) -> Key {
        self.key(Kind::Claim).text(subject)
    }

    fn head(self, subject: &str, claim_id: Uuid) -> Vec<u8> {
        self.claims(subject).fixed(claim_id.as_bytes()).into_bytes()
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

    const fn action(&self) -> Action {
        match self.change {
            Change::Record { verified: false, .. } => Action::Assert,
            Change::Record { .. } | Change::Correct { .. } => Action::Decide,
        }
    }
}

impl Change {
    /// What becomes of the versions known until `now`.
    fn apply(
        &self, head: Option<&Head>, known: &[Version], basis: &Basis, now: Timestamp,
    ) -> Result<Outcome, StoreError> {
        let revision = head.map_or(0, |head| head.revision);
        match self {
            Self::Record { value, valid, verified, cardinality } => {
                if head.is_some_and(|head| head.cardinality != *cardinality) {
                    let reason = "differs from what the claim was created with";
                    return Err(InvalidInput::new("cardinality", reason).into());
                }
                if *verified && conflicts(known, *cardinality, value, valid) {
                    return Err(StoreError::FactConflict { revision });
                }
                let recorded = Span { from: now, to: None };
                let (value, valid, basis) = (value.clone(), *valid, basis.clone());
                let version = Version { value, valid, recorded, verified: *verified, basis };
                Ok(Outcome { closed: Vec::new(), added: vec![version] })
            }
            Self::Correct { correction, based_on } => {
                let Some(head) = head.filter(|head| head.revision == *based_on) else {
                    return Err(StoreError::FactChanged { revision });
                };
                if (head.cardinality == Cardinality::Many) != correction.replaces.is_some() {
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
        let mut batch = WriteBatch::default();
        let recorded = self.write_claim(&mut batch, space, request, &basis, now)?;
        if let Some(key) = &request.idempotency_key {
            let receipt = Receipt { actor: basis.actor, fingerprint, recorded };
            self.put(&mut batch, KNOWLEDGE, &space.receipt(key), &receipt)?;
        }
        self.commit(batch)?;
        Ok(recorded)
    }

    fn replay_fact(
        &self, space: Space<'_>, actor: &Principal, request: &FactRequest, fingerprint: Fingerprint,
    ) -> Result<Option<Recorded>, StoreError> {
        let Some(key) = &request.idempotency_key else { return Ok(None) };
        match self.get::<Receipt>(KNOWLEDGE, &space.receipt(key))? {
            None => Ok(None),
            Some(receipt) if receipt.actor != *actor => Err(StoreError::KeyTaken),
            Some(receipt) if receipt.fingerprint != fingerprint => Err(StoreError::FactKeyReused),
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

    fn write_claim(
        &self, batch: &mut WriteBatch, space: Space<'_>, request: &FactRequest, basis: &Basis,
        now: Timestamp,
    ) -> Result<Recorded, StoreError> {
        let FactRequest { claim, change, .. } = request;
        let claim_id = claim.id(space.scope);
        let head: Option<Head> = self.get(KNOWLEDGE, &space.head(&claim.subject, claim_id))?;
        let known: Vec<(Box<[u8]>, Version)> =
            self.scan(KNOWLEDGE, &space.versions(Kind::Known, claim_id).into_bytes())?;
        let (keys, mut versions): (Vec<_>, Vec<_>) = known.into_iter().unzip();
        // The clock may have been set back.
        let earliest = head.as_ref().map(|head| head.recorded_at.as_micros() + 1);
        let now = now.max(earliest.map_or(now, Timestamp::from_micros));
        let outcome = change.apply(head.as_ref(), &versions, basis, now)?;
        if versions.len() - outcome.closed.len() + outcome.added.len() > MAX_KNOWN {
            return Err(InvalidInput::new("valid", "the claim has too many spans").into());
        }
        let revision = head.as_ref().map_or(0, |head| head.revision) + 1;
        for (ordinal, position) in (0..).zip(outcome.closed) {
            let (Some(key), Some(version)) = (keys.get(position), versions.get_mut(position))
            else {
                return Err(StoreError::Corrupt);
            };
            version.recorded.to = Some(now);
            let closed = space.versions(Kind::Closed, claim_id).number(ordered(now));
            self.delete(batch, KNOWLEDGE, key)?;
            self.put(batch, KNOWLEDGE, &closed.number(ordinal).into_bytes(), version)?;
        }
        for (ordinal, version) in (0..).zip(&outcome.added) {
            let key = space.versions(Kind::Known, claim_id).number(revision).number(ordinal);
            self.put(batch, KNOWLEDGE, &key.into_bytes(), version)?;
        }
        let cardinality = match (head, change) {
            (Some(head), _) => head.cardinality,
            (None, Change::Record { cardinality, .. }) => *cardinality,
            (None, Change::Correct { .. }) => return Err(StoreError::Corrupt),
        };
        let sequence = self.advance(batch, &sequence_key(space.tenant), 1)?;
        let head = Head { claim: claim.clone(), cardinality, revision, sequence, recorded_at: now };
        self.put_head(batch, space, claim_id, &head)?;
        Ok(Recorded { claim_id, revision, recorded_at: now, replayed: false })
    }

    /// The head of a claim, with all that must change along with it.
    fn put_head(
        &self, batch: &mut WriteBatch, space: Space<'_>, claim_id: Uuid, head: &Head,
    ) -> Result<(), StoreError> {
        let Head { claim, sequence, .. } = head;
        self.put(batch, KNOWLEDGE, &space.head(&claim.subject, claim_id), head)?;
        let place = Place { scope: space.scope.clone(), subject: claim.subject.clone() };
        self.put(batch, KNOWLEDGE, &place_key(space.tenant, claim_id), &place)?;
        self.put(batch, KNOWLEDGE, &space.key(Kind::NewestFactInScope).into_bytes(), sequence)?;
        self.log_change(batch, space.tenant, *sequence, LogEntry::Claim { claim_id })
    }

    /// A claim as it is now, for the server's own indexing: its names and every
    /// value known now. It checks no access, so nothing from it may reach a caller.
    ///
    /// # Errors
    /// Fails if a record cannot be read.
    pub fn claim_to_index(
        &self, tenant: Uuid, claim_id: Uuid,
    ) -> Result<Option<ClaimText>, StoreError> {
        // One view, so that the text is of the revision it is stored under.
        let view = self.snapshot();
        let place = self.get_at::<Place>(&view, KNOWLEDGE, &place_key(tenant, claim_id))?;
        let Some(Place { scope, subject }) = place else { return Ok(None) };
        let space = Space { tenant, scope: &scope };
        let head = self.get_at::<Head>(&view, KNOWLEDGE, &space.head(&subject, claim_id))?;
        let Head { claim, sequence, recorded_at, .. } = head.ok_or(StoreError::Corrupt)?;
        let mut values = BTreeSet::new();
        let prefix = space.versions(Kind::Known, claim_id).into_bytes();
        let mode = IteratorMode::From(&prefix, Direction::Forward);
        for entry in view.iterator_cf(self.family(KNOWLEDGE)?, mode) {
            let (key, value) = entry?;
            if !key.starts_with(&prefix) {
                break;
            }
            let version: Version = decode(&value)?;
            values.insert(match version.value {
                Value::String(text) => text,
                other => other.to_string(),
            });
        }
        if values.is_empty() {
            return Ok(None);
        }
        let Claim { subject, predicate, qualifiers } = claim;
        let named = qualifiers.into_iter().flat_map(<[String; 2]>::from);
        let parts: Vec<_> = [subject, predicate].into_iter().chain(named).chain(values).collect();
        let text = parts.join("\n");
        Ok(Some(ClaimText { scope, sequence, recorded_at, text }))
    }

    /// The versions that held at one moment, as known at another. Access and all
    /// records are read from one view.
    ///
    /// # Errors
    /// Returns [`StoreError::Denied`] unless the caller may recall the scope.
    pub fn ask(
        &self, identity: &Identity, scope: &ScopePath, question: &Question,
        clock: impl Fn() -> Timestamp,
    ) -> Result<Answer, StoreError> {
        let view = self.snapshot();
        self.check_access_at(&view, identity, scope, Action::Recall, &clock)?;
        let space = Space { tenant: identity.tenant(), scope };
        let valid_at = question.valid_at.unwrap_or_else(clock);
        let prefix = space.claims(&question.subject).into_bytes();
        let start = IteratorMode::From(&prefix, Direction::Forward);
        let mut answer = Answer { claims: Vec::new(), more: false };
        for entry in view.iterator_cf(self.family(KNOWLEDGE)?, start) {
            let (key, value) = entry?;
            let Some(claim_id) = key.strip_prefix(prefix.as_slice()) else { break };
            let claim_id = Uuid::from_slice(claim_id).map_err(|_| StoreError::Corrupt)?;
            let head: Head = decode(&value)?;
            if !question.matches(&head.claim) {
                continue;
            }
            let versions = self.versions_at(&view, space, claim_id, valid_at, question.known_at)?;
            if versions.is_empty() {
                continue;
            }
            if answer.claims.len() == question.limit {
                answer.more = true;
                break;
            }
            let Head { claim, cardinality, revision, .. } = head;
            answer.claims.push(ClaimState { claim_id, claim, cardinality, revision, versions });
        }
        Ok(answer)
    }

    fn versions_at(
        &self, view: &Snapshot<'_>, space: Space<'_>, claim_id: Uuid, valid_at: Timestamp,
        known_at: Option<Timestamp>,
    ) -> Result<Vec<Version>, StoreError> {
        let mut found = Vec::new();
        let mut collect = |prefix: Vec<u8>, start: &[u8]| {
            let mode = IteratorMode::From(start, Direction::Forward);
            for entry in view.iterator_cf(self.family(KNOWLEDGE)?, mode) {
                let (key, value) = entry?;
                if !key.starts_with(&prefix) {
                    break;
                }
                let version: Version = decode(&value)?;
                let known = known_at.is_none_or(|moment| version.recorded.contains(moment));
                if known && version.valid.contains(valid_at) {
                    found.push(version);
                }
            }
            Ok::<_, StoreError>(())
        };
        let known = space.versions(Kind::Known, claim_id).into_bytes();
        collect(known.clone(), &known)?;
        if let Some(moment) = known_at {
            // Those closed at that moment or before were not known then.
            let after = ordered(moment).saturating_add(1);
            let closed = || space.versions(Kind::Closed, claim_id);
            collect(closed().into_bytes(), &closed().number(after).into_bytes())?;
        }
        Ok(found)
    }
}

impl Question {
    fn matches(&self, claim: &Claim) -> bool {
        self.predicate.as_ref().is_none_or(|predicate| *predicate == claim.predicate)
            && self.qualifiers.iter().all(|(name, value)| claim.qualifiers.get(name) == Some(value))
    }
}

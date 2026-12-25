//! Questions about facts, and what search reads of them.

use std::collections::{BTreeMap, BTreeSet};

use anvay_core::{Action, Cardinality, Claim, ScopePath, Timestamp, Version};
use rocksdb::{Direction, IteratorMode, Snapshot};
use serde_json::Value;
use uuid::Uuid;

use super::{Head, Place, Space, ordered, place_key};
use crate::keys::{KNOWLEDGE, Kind};
use crate::records::decode;
use crate::{Identity, Store, StoreError};

/// An answer ends after the claim that goes beyond this.
const MAX_ANSWER_BYTES: usize = 1024 * 1024;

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
    /// Further claims were left out.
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

impl Store {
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
        let mut bytes = 0;
        for entry in view.iterator_cf(self.family(KNOWLEDGE)?, start) {
            let (key, value) = entry?;
            let Some(claim_id) = key.strip_prefix(prefix.as_slice()) else { break };
            let claim_id = Uuid::from_slice(claim_id).map_err(|_| StoreError::Corrupt)?;
            let full = bytes > MAX_ANSWER_BYTES;
            let head: Head = decode(&value)?;
            if !question.matches(&head.claim) {
                continue;
            }
            let known_at = question.known_at;
            let versions =
                self.versions_at(&view, space, claim_id, valid_at, known_at, &mut bytes)?;
            if versions.is_empty() {
                continue;
            }
            if answer.claims.len() == question.limit || full {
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
        known_at: Option<Timestamp>, bytes: &mut usize,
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
                    *bytes += value.len();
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

impl Store {
    /// Passes the claims that are still as the index saw them to `each`, in order,
    /// with the versions that hold and are known now, until it returns `false`. A
    /// candidate is a claim ID with the number of the change that the index saw.
    ///
    /// Returns `false` if a claim was left out because it has changed since.
    ///
    /// # Errors
    /// Returns [`StoreError::Denied`] unless the caller may recall the scope.
    pub fn recall_facts(
        &self, identity: &Identity, scope: &ScopePath,
        candidates: impl IntoIterator<Item = (Uuid, u64)>, clock: impl Fn() -> Timestamp,
        mut each: impl FnMut(ClaimState) -> bool,
    ) -> Result<bool, StoreError> {
        let view = self.snapshot();
        self.check_access_at(&view, identity, scope, Action::Recall, &clock)?;
        let space = Space { tenant: identity.tenant(), scope };
        let now = clock();
        let mut unchanged = true;
        for (claim_id, sequence) in candidates {
            let state = match self.claim_now(&view, space, claim_id, sequence, now) {
                // One damaged claim must not hide the others.
                Err(error) if error.is_damage() => {
                    tracing::error!(%claim_id, %error, "a claim cannot be read, so recall leaves it out");
                    continue;
                }
                state => state?,
            };
            let Some(state) = state else {
                unchanged = false;
                continue;
            };
            if !state.versions.is_empty() && !each(state) {
                break;
            }
        }
        Ok(unchanged)
    }

    /// Nothing if the claim has changed since `sequence`.
    fn claim_now(
        &self, view: &Snapshot<'_>, space: Space<'_>, claim_id: Uuid, sequence: u64, now: Timestamp,
    ) -> Result<Option<ClaimState>, StoreError> {
        let place: Option<Place> =
            self.get_at(view, KNOWLEDGE, &place_key(space.tenant, claim_id))?;
        // What the index says about scopes is not trusted.
        let Some(place) = place.filter(|place| place.scope == *space.scope) else {
            return Ok(None);
        };
        let head: Option<Head> =
            self.get_at(view, KNOWLEDGE, &space.head(&place.subject, claim_id))?;
        let Head { claim, cardinality, revision, sequence: newest, .. } =
            head.ok_or(StoreError::Corrupt)?;
        if newest != sequence {
            return Ok(None);
        }
        let versions = self.versions_at(view, space, claim_id, now, None, &mut 0)?;
        Ok(Some(ClaimState { claim_id, claim, cardinality, revision, versions }))
    }

    /// Whether a change after `position` added or changed a claim of this scope.
    ///
    /// # Errors
    /// Fails if the record cannot be read.
    pub fn facts_changed_after(
        &self, tenant: Uuid, scope: &ScopePath, position: u64,
    ) -> Result<bool, StoreError> {
        let key = Space { tenant, scope }.key(Kind::NewestFactInScope).into_bytes();
        match self.get::<u64>(KNOWLEDGE, &key) {
            // Unknown, so it may have.
            Err(error) if error.is_damage() => Ok(true),
            newest => Ok(newest?.is_some_and(|newest| newest > position)),
        }
    }
}

impl Question {
    fn matches(&self, claim: &Claim) -> bool {
        self.predicate.as_ref().is_none_or(|predicate| *predicate == claim.predicate)
            && self.qualifiers.iter().all(|(name, value)| claim.qualifiers.get(name) == Some(value))
    }
}

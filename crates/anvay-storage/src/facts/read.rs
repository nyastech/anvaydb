//! Questions about facts, and what search reads of them.

use std::collections::{BTreeMap, BTreeSet};

use anvay_core::{
    Action, Cardinality, Claim, InvalidInput, ScopePath, Timestamp, Version, check_names,
};
use rocksdb::{Direction, IteratorMode, Snapshot};
use serde_json::Value;
use uuid::Uuid;

use super::{Head, Place, Space, place_key};
use crate::keys::{KNOWLEDGE, Kind};
use crate::records::decode;
use crate::{Identity, Store, StoreError};

/// An answer ends after the claim that goes beyond this.
const MAX_ANSWER_BYTES: usize = 1024 * 1024;
/// What a stored version or claim grows by at most in a reply, besides quotes.
const REPLY_EXTRA: usize = 512;
/// What one question may read, in records of usual size. It ends after the claim
/// that goes beyond this.
const MAX_READS: usize = 20_000;
/// Larger records count as several.
const READ_BYTES: usize = 1024;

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
    /// Nothing if it never had a verified value.
    pub cardinality: Option<Cardinality>,
    /// The present one, also when asking about the past. It counts the changes of
    /// the verified values.
    pub revision: u64,
    pub versions: Vec<Version>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub claims: Vec<ClaimState>,
    /// There may be further claims. A question that names all of a claim is
    /// answered whatever else there is.
    pub more: bool,
    /// A claim was left out because its records are damaged.
    pub unreadable: bool,
}

/// How far a recall of facts went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recalled {
    /// Nothing was left out because it has changed since the index saw it.
    pub unchanged: bool,
    /// A claim was left out because its records are damaged.
    pub unreadable: bool,
    /// All candidates were read, or left out for one of the reasons known.
    pub finished: bool,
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
    /// What is damaged is left out. The claim can then still be found by the rest,
    /// and a recall that finds it reports the damage. Without its place it is lost.
    ///
    /// # Errors
    /// Fails if its place cannot be read.
    pub fn claim_to_index(
        &self, tenant: Uuid, claim_id: Uuid,
    ) -> Result<Option<ClaimText>, StoreError> {
        // One view, so that the text is of the revision it is stored under.
        let view = self.snapshot();
        let place = self.get_at::<Place>(&view, KNOWLEDGE, &place_key(tenant, claim_id))?;
        let Some(Place { scope, subject, predicate }) = place else { return Ok(None) };
        let space = Space { tenant, scope: &scope };
        let head = space.head(&subject, &predicate, claim_id);
        let head = match self.get_at::<Head>(&view, KNOWLEDGE, &head) {
            Err(error) if !error.is_damage() => return Err(error),
            head => head.ok().flatten(),
        };
        let (values, complete) = self.values_now(&view, space, claim_id)?;
        if values.is_empty() && complete && head.is_some() {
            return Ok(None);
        }
        if head.is_none() || !complete {
            tracing::error!(%claim_id, "a claim is damaged, so only what is left is searchable");
        }
        let (sequence, recorded_at) = head
            .as_ref()
            .map_or((0, Timestamp::from_micros(0)), |head| (head.sequence, head.recorded_at));
        let qualifiers = head.map_or_else(BTreeMap::new, |head| head.claim.qualifiers);
        let named = qualifiers.into_iter().flat_map(<[String; 2]>::from);
        let parts: Vec<_> = [subject, predicate].into_iter().chain(named).chain(values).collect();
        let text = parts.join("\n");
        Ok(Some(ClaimText { scope, sequence, recorded_at, text }))
    }

    /// The values known now that can be read, and whether these are all.
    fn values_now(
        &self, view: &Snapshot<'_>, space: Space<'_>, claim_id: Uuid,
    ) -> Result<(BTreeSet<String>, bool), StoreError> {
        let (mut values, mut complete) = (BTreeSet::new(), true);
        let prefix = space.versions(Kind::Known, claim_id).into_bytes();
        let mode = IteratorMode::From(&prefix, Direction::Forward);
        for entry in view.iterator_cf(self.family(KNOWLEDGE)?, mode) {
            let (key, value) = match entry.map_err(StoreError::from) {
                // Nothing after this can be read.
                Err(error) if error.is_damage() => return Ok((values, false)),
                entry => entry?,
            };
            if !key.starts_with(&prefix) {
                break;
            }
            match decode::<Version>(&value) {
                Ok(Version { value: Value::String(text), .. }) => _ = values.insert(text),
                Ok(version) => _ = values.insert(version.value.to_string()),
                Err(_) => complete = false,
            }
        }
        Ok((values, complete))
    }

    /// The versions that held at one moment, as known at another. Access and all
    /// records are read from one view.
    ///
    /// # Errors
    /// Returns [`StoreError::Denied`] unless the caller may recall the scope. Fails
    /// if no claim can have the names given.
    pub fn ask(
        &self, identity: &Identity, scope: &ScopePath, question: &Question,
        clock: impl Fn() -> Timestamp,
    ) -> Result<Answer, StoreError> {
        question.validate()?;
        let view = self.snapshot();
        self.check_access_at(&view, identity, scope, Action::Recall, &clock)?;
        let space = Space { tenant: identity.tenant(), scope };
        let valid_at = question.valid_at.unwrap_or_else(clock);
        let answer = Answer { claims: Vec::new(), more: false, unreadable: false };
        let erasing = self.is_erasing_at(&view, space.tenant, scope)?;
        let mut reader = Reader {
            store: self,
            view: &view,
            space,
            erasing,
            question,
            valid_at,
            used: Used::default(),
            answer,
        };
        // First, so that no number of other claims can keep it from being found.
        let named = question.named();
        let named_id = named.as_ref().map(|claim| claim.id(scope));
        if let (Some(claim), Some(id)) = (&named, named_id) {
            let key = space.head(&claim.subject, &claim.predicate, id);
            if let Some(head) = self.get_at(&view, KNOWLEDGE, &key).transpose() {
                reader.take(id, head)?;
            }
        }
        let prefix = question.prefix(space);
        let start = IteratorMode::From(&prefix, Direction::Forward);
        for entry in view.iterator_cf(self.family(KNOWLEDGE)?, start) {
            let (key, value) = entry?;
            if !key.starts_with(&prefix) {
                break;
            }
            let claim_id = key.last_chunk().map(|id| Uuid::from_bytes(*id));
            let claim_id = claim_id.ok_or(StoreError::Corrupt)?;
            reader.used.read(value.len());
            if named_id != Some(claim_id) && !reader.take(claim_id, decode(&value))? {
                break;
            }
        }
        Ok(reader.answer)
    }

    /// The versions of a claim that held at `valid_at`, as known at `known_at`, from
    /// the one that was recorded first. While events of the scope are `erasing`, it
    /// also returns whether a version known then was left out because of that.
    fn versions_at(
        &self, (view, space, erasing): (&Snapshot<'_>, Space<'_>, bool),
        (claim_id, head): (Uuid, &Head), valid_at: Timestamp, known_at: Option<Timestamp>,
        used: &mut Used,
    ) -> Result<(Vec<Version>, bool), StoreError> {
        let mut found = Vec::new();
        let mut collect = |version: Version, size| {
            used.read(size);
            let known = known_at.is_none_or(|moment| version.recorded.contains(moment));
            if known && (erasing || version.valid.contains(valid_at)) {
                found.push((version, size));
            }
        };
        let prefix = space.versions(Kind::Known, claim_id).into_bytes();
        let mode = IteratorMode::From(&prefix, Direction::Forward);
        for entry in view.iterator_cf(self.family(KNOWLEDGE)?, mode) {
            let (key, value) = entry?;
            if !key.starts_with(&prefix) {
                break;
            }
            collect(decode(&value)?, value.len());
        }
        if let Some(moment) = known_at {
            let changed = (head.created_at, head.recorded_at);
            let seeks = self.closed_at(view, space, claim_id, moment, changed, collect)?;
            used.reads += seeks;
        }
        let hidden = erasing && self.leave_out_erased(view, space.tenant, &mut found)?;
        found.retain(|(version, _)| version.valid.contains(valid_at));
        used.reply += found.iter().map(|(_, size)| size + REPLY_EXTRA).sum::<usize>();
        let mut found: Vec<_> = found.into_iter().map(|(version, _)| version).collect();
        found.sort_by_key(|version| version.recorded.from);
        Ok((found, hidden))
    }
}

/// What a question has read and found so far.
#[derive(Default)]
struct Used {
    reads: usize,
    /// Bytes of the reply.
    reply: usize,
}

impl Used {
    const fn read(&mut self, size: usize) {
        self.reads += 1 + size / READ_BYTES;
    }

    const fn up(&self) -> bool {
        self.reads > MAX_READS || self.reply > MAX_ANSWER_BYTES
    }
}

/// One question while it is answered.
struct Reader<'a> {
    store: &'a Store,
    view: &'a Snapshot<'a>,
    space: Space<'a>,
    erasing: bool,
    question: &'a Question,
    valid_at: Timestamp,
    used: Used,
    answer: Answer,
}

impl Reader<'_> {
    /// Adds a claim if it answers the question. Returns `false` if the answer is
    /// as long as it may be.
    fn take(&mut self, claim_id: Uuid, head: Result<Head, StoreError>) -> Result<bool, StoreError> {
        if self.used.up() {
            self.answer.more = true;
            return Ok(false);
        }
        let found = match head.and_then(|head| self.state(claim_id, head)) {
            // One damaged claim must not hide the others.
            Err(error) if error.is_damage() => {
                tracing::error!(%claim_id, %error, "a claim cannot be read, so an answer lacks it");
                self.answer.unreadable = true;
                return Ok(true);
            }
            found => found?,
        };
        let Some(state) = found else { return Ok(true) };
        if self.answer.claims.len() == self.question.limit {
            self.answer.more = true;
            return Ok(false);
        }
        self.answer.claims.push(state);
        Ok(true)
    }

    fn state(&mut self, claim_id: Uuid, head: Head) -> Result<Option<ClaimState>, StoreError> {
        if !self.question.matches(&head.claim) {
            return Ok(None);
        }
        let (valid_at, known_at) = (self.valid_at, self.question.known_at);
        let claim = (claim_id, &head);
        let (versions, _) = self.store.versions_at(
            (self.view, self.space, self.erasing),
            claim,
            valid_at,
            known_at,
            &mut self.used,
        )?;
        if versions.is_empty() {
            return Ok(None);
        }
        let Head { claim, cardinality, revision, .. } = head;
        let names = claim.qualifiers.iter().map(|(name, value)| name.len() + value.len());
        self.used.reply += names.sum::<usize>() + claim.subject.len() + claim.predicate.len();
        self.used.reply += REPLY_EXTRA;
        Ok(Some(ClaimState { claim_id, claim, cardinality, revision, versions }))
    }
}

impl Store {
    /// Passes the claims that are still as the index saw them to `each`, in order,
    /// with the versions that hold and are known now, until it returns `false`. If
    /// only unverified values have changed, it passes the verified ones, so that
    /// nobody can hide these by guessing. A candidate is a claim ID with the number
    /// of the change that the index saw.
    ///
    /// # Errors
    /// Returns [`StoreError::Denied`] unless the caller may recall the scope.
    pub fn recall_facts(
        &self, identity: &Identity, scope: &ScopePath,
        candidates: impl IntoIterator<Item = (Uuid, u64)>, clock: impl Fn() -> Timestamp,
        mut each: impl FnMut(ClaimState) -> bool,
    ) -> Result<Recalled, StoreError> {
        let view = self.snapshot();
        self.check_access_at(&view, identity, scope, Action::Recall, &clock)?;
        let space = Space { tenant: identity.tenant(), scope };
        let erasing = self.is_erasing_at(&view, space.tenant, scope)?;
        let now = clock();
        let look = (&view, space, erasing);
        let mut recalled = Recalled { unchanged: true, unreadable: false, finished: true };
        let mut used = Used::default();
        for (claim_id, sequence) in candidates {
            if used.reads > MAX_READS {
                recalled.finished = false;
                break;
            }
            used.read(0);
            let state = match self.claim_now(look, (claim_id, sequence), now, &mut used) {
                // One damaged claim must not hide the others.
                Err(error) if error.is_damage() => {
                    tracing::error!(%claim_id, %error, "a claim cannot be read, so recall leaves it out");
                    recalled.unreadable = true;
                    continue;
                }
                state => state?,
            };
            let (state, current) = state.map_or((None, false), |(state, now)| (Some(state), now));
            recalled.unchanged &= current;
            let Some(state) = state else { continue };
            if !state.versions.is_empty() && !each(state) {
                recalled.finished = false;
                break;
            }
        }
        Ok(recalled)
    }

    /// Nothing if a verified value has changed since `sequence`. Also returns whether
    /// nothing else has.
    fn claim_now(
        &self, look: (&Snapshot<'_>, Space<'_>, bool), (claim_id, sequence): (Uuid, u64),
        now: Timestamp, used: &mut Used,
    ) -> Result<Option<(ClaimState, bool)>, StoreError> {
        let (view, space, _) = look;
        let place: Option<Place> =
            self.get_at(view, KNOWLEDGE, &place_key(space.tenant, claim_id))?;
        // What the index says about scopes is not trusted.
        let Some(place) = place.filter(|place| place.scope == *space.scope) else {
            return Ok(None);
        };
        let key = space.head(&place.subject, &place.predicate, claim_id);
        let head = self.get_at::<Head>(view, KNOWLEDGE, &key)?.ok_or(StoreError::Corrupt)?;
        let current = head.sequence == sequence;
        if !current && (head.verified_sequence == 0 || head.verified_sequence > sequence) {
            return Ok(None);
        }
        let (mut versions, hidden) = self.versions_at(look, (claim_id, &head), now, None, used)?;
        if hidden {
            // The index may have found it by a value that is erased.
            return Ok(None);
        }
        versions.retain(|version| current || version.verified);
        let Head { claim, cardinality, revision, .. } = head;
        let state = ClaimState { claim_id, claim, cardinality, revision, versions };
        Ok(Some((state, current)))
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
    fn validate(&self) -> Result<(), InvalidInput> {
        check_names(&self.subject, self.predicate.as_deref(), &self.qualifiers)
    }

    /// Of the keys of all claims that may match.
    fn prefix(&self, space: Space<'_>) -> Vec<u8> {
        let claims = space.claims(&self.subject);
        let predicate = self.predicate.as_ref();
        predicate.map_or_else(|| claims.clone(), |name| claims.clone().text(name)).into_bytes()
    }

    /// The claim that has exactly the names given.
    fn named(&self) -> Option<Claim> {
        let (subject, qualifiers) = (self.subject.clone(), self.qualifiers.clone());
        let predicate = self.predicate.clone()?;
        Some(Claim { subject, predicate, qualifiers })
    }

    fn matches(&self, claim: &Claim) -> bool {
        self.predicate.as_ref().is_none_or(|predicate| *predicate == claim.predicate)
            && self.qualifiers.iter().all(|(name, value)| claim.qualifiers.get(name) == Some(value))
    }
}

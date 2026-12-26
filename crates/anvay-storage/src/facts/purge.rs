//! What becomes of facts when events that they rest on are erased. See
//! `docs/decisions/0010-erasing-events.md`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::Ordering;

use anvay_core::{Basis, ScopePath, Version};
use rocksdb::{Direction, IteratorMode, Snapshot, WriteBatch};
use uuid::Uuid;

use super::{Head, Receipt, Space, place_key};
use crate::changes::sequence_key;
use crate::keys::{KNOWLEDGE, Key, Kind};
use crate::records::{Change as LogEntry, decode};
use crate::{Store, StoreError};

/// Closed versions rewritten in one write, so that captures get their turn in between.
const VERSIONS_PER_WRITE: usize = 100;

/// What an erasure leaves of a version.
enum Rest {
    All(Version),
    Part(Version),
    Nothing,
}

/// Which events are erased. Each is looked up once.
struct Sources<F> {
    known: BTreeMap<Uuid, bool>,
    is_erased: F,
}

impl<F: FnMut(Uuid) -> Result<bool, StoreError>> Sources<F> {
    const fn new(is_erased: F) -> Self {
        Self { known: BTreeMap::new(), is_erased }
    }

    /// Takes out the erased sources. Returns whether there were some, and whether no
    /// source is left.
    fn take_from(&mut self, basis: &mut Basis) -> Result<(bool, bool), StoreError> {
        let before = basis.sources.len();
        let mut left = Vec::with_capacity(before);
        for source in std::mem::take(&mut basis.sources) {
            let erased = if let Some(erased) = self.known.get(&source) {
                *erased
            } else {
                let erased = (self.is_erased)(source)?;
                self.known.insert(source, erased);
                erased
            };
            if !erased {
                left.push(source);
            }
        }
        basis.sources = left;
        let changed = basis.sources.len() < before;
        Ok((changed, changed && basis.sources.is_empty()))
    }

    fn rest(&mut self, mut version: Version) -> Result<Rest, StoreError> {
        let (mut changed, unsupported) = self.take_from(&mut version.basis)?;
        if unsupported {
            return Ok(Rest::Nothing);
        }
        if let Some(closed_by) = &mut version.closed_by {
            let (fewer, unsupported) = self.take_from(closed_by)?;
            changed |= fewer;
            if unsupported {
                closed_by.reason = None;
            }
        }
        Ok(if changed { Rest::Part(version) } else { Rest::All(version) })
    }
}

pub(super) fn dependents(tenant: Uuid, event_id: Uuid) -> Key {
    Key::tenant(Kind::Dependent, tenant).fixed(event_id.as_bytes())
}

pub(super) fn dependent_keys(tenant: Uuid, event_id: Uuid) -> Key {
    Key::tenant(Kind::DependentKey, tenant).fixed(event_id.as_bytes())
}

pub(super) fn unknown_sources(tenant: Uuid, scope: &str) -> Key {
    Key::tenant(Kind::UnknownSources, tenant).text(scope)
}

pub(super) fn last_revision_key(tenant: Uuid, claim_id: Uuid) -> Vec<u8> {
    Key::tenant(Kind::LastRevision, tenant).fixed(claim_id.as_bytes()).into_bytes()
}

impl Store {
    /// Notes that a claim and the key of its request rest on these events.
    pub(super) fn list_sources(
        &self, batch: &mut WriteBatch, space: Space<'_>, sources: &[Uuid], claim_id: Uuid,
        key: Option<&str>,
    ) -> Result<(), StoreError> {
        for source in sources {
            let claim = dependents(space.tenant, *source).fixed(claim_id.as_bytes());
            self.put(batch, KNOWLEDGE, &claim.into_bytes(), &true)?;
            if let Some(key) = key {
                let listed = dependent_keys(space.tenant, *source).text(key).into_bytes();
                self.put(batch, KNOWLEDGE, &listed, &key)?;
            }
        }
        Ok(())
    }

    /// Fails while it is not known what rests on the events of the scope.
    pub(crate) fn require_dependents(
        &self, tenant: Uuid, scope: &ScopePath,
    ) -> Result<(), StoreError> {
        let unknown = unknown_sources(tenant, scope.as_str()).into_bytes();
        if self.get::<bool>(KNOWLEDGE, &unknown)?.is_some() || self.unlisted.load(Ordering::Relaxed)
        {
            return Err(StoreError::Inconsistent("the facts that rest on events are not listed"));
        }
        Ok(())
    }

    /// Purges every claim that names one of these erased events. Returns whether there
    /// were any. The claims stay on the lists of the events until
    /// [`Self::forget_dependents`], so that a repetition gives the same answer.
    pub(crate) fn purge_claims_of(
        &self, tenant: Uuid, scope: &ScopePath, event_ids: impl Iterator<Item = Uuid>,
    ) -> Result<bool, StoreError> {
        let mut claims = BTreeSet::new();
        for event_id in event_ids {
            let prefix = dependents(tenant, event_id).into_bytes();
            for (key, _) in self.scan::<bool>(KNOWLEDGE, &prefix)? {
                claims.insert(Uuid::from_bytes(*key.last_chunk().ok_or(StoreError::Corrupt)?));
            }
        }
        for claim_id in &claims {
            self.purge_claim(Space { tenant, scope }, *claim_id)?;
        }
        Ok(!claims.is_empty())
    }

    fn purge_claim(&self, space: Space<'_>, claim_id: Uuid) -> Result<(), StoreError> {
        {
            let _guard = self.begin_last()?;
            self.purge_known(space, claim_id)?;
        }
        // A version that is closed meanwhile was purged above.
        for kind in [Kind::ClosedByStart, Kind::ClosedByEnd] {
            let mut after = space.versions(kind, claim_id).into_bytes();
            while let Some(last) = self.purge_closed(space, claim_id, kind, &after)? {
                after = last;
            }
        }
        let _guard = self.begin_last()?;
        self.forget_claim(space, claim_id)
    }

    /// Purges the versions known now. The caller must hold the coordinator lock.
    pub(super) fn purge_known(&self, space: Space<'_>, claim_id: Uuid) -> Result<(), StoreError> {
        let mut sources = Sources::new(|event_id| self.is_erased(space.tenant, event_id));
        let mut batch = WriteBatch::default();
        let (mut verified, mut unverified, mut left) = (false, false, false);
        let known = space.versions(Kind::Known, claim_id);
        for (place, version) in self.known(space, claim_id)? {
            let key = known.clone().number(place).into_bytes();
            let was_verified = version.verified;
            match sources.rest(version)? {
                Rest::All(_) => left |= was_verified,
                Rest::Part(version) => {
                    left |= was_verified;
                    self.put(&mut batch, KNOWLEDGE, &key, &version)?;
                }
                Rest::Nothing => {
                    self.delete(&mut batch, KNOWLEDGE, &key)?;
                    verified |= was_verified;
                    unverified |= !was_verified;
                }
            }
        }
        if verified || unverified {
            let place = self.get(KNOWLEDGE, &place_key(space.tenant, claim_id))?;
            let super::Place { subject, predicate, .. } = place.ok_or(StoreError::Corrupt)?;
            let key = space.head(&subject, &predicate, claim_id);
            let mut head: Head = self.get(KNOWLEDGE, &key)?.ok_or(StoreError::Corrupt)?;
            head.sequence = self.advance(&mut batch, &sequence_key(space.tenant), 1)?;
            // The index may still find the claim by what was erased.
            head.verified_sequence = head.sequence;
            if verified {
                // A correction based on what was erased must not count.
                head.revision += 1;
                // Nor must an erased value decide how many there can be.
                head.cardinality = head.cardinality.filter(|_| left);
            }
            self.put_head(&mut batch, space, claim_id, &head)?;
        }
        if batch.is_empty() { Ok(()) } else { self.commit(batch) }
    }

    /// Purges some of the closed versions after a key. Returns the last one, unless
    /// that was the end.
    fn purge_closed(
        &self, space: Space<'_>, claim_id: Uuid, kind: Kind, after: &[u8],
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let _guard = self.begin_last()?;
        let prefix = space.versions(kind, claim_id).into_bytes();
        let mut sources = Sources::new(|event_id| self.is_erased(space.tenant, event_id));
        let mut batch = WriteBatch::default();
        let mut last = None;
        let mode = IteratorMode::From(after, Direction::Forward);
        let entries = self.db.iterator_cf(self.family(KNOWLEDGE)?, mode);
        let mut verified = false;
        for (count, entry) in entries.enumerate() {
            let (key, value) = entry?;
            if !key.starts_with(&prefix) {
                last = None;
                break;
            }
            if count > VERSIONS_PER_WRITE {
                break;
            }
            let version: Version = decode(&value)?;
            let was_verified = version.verified;
            match sources.rest(version)? {
                Rest::All(_) => {}
                Rest::Part(version) => self.put(&mut batch, KNOWLEDGE, &key, &version)?,
                Rest::Nothing => {
                    self.delete(&mut batch, KNOWLEDGE, &key)?;
                    verified |= was_verified;
                }
            }
            last = Some(key.into_vec());
        }
        if verified {
            self.forget_cardinality(&mut batch, space, claim_id)?;
        }
        if !batch.is_empty() {
            self.commit(batch)?;
        }
        // Starting again at the last one makes no difference, unless it is the only one.
        Ok(last.filter(|last| last != after))
    }

    /// The value that decided how many there can be may be erased. Unless a verified one
    /// is known now, the next one decides it.
    fn forget_cardinality(
        &self, batch: &mut WriteBatch, space: Space<'_>, claim_id: Uuid,
    ) -> Result<(), StoreError> {
        if self.known(space, claim_id)?.iter().any(|(_, version)| version.verified) {
            return Ok(());
        }
        let place = self.get::<super::Place>(KNOWLEDGE, &place_key(space.tenant, claim_id))?;
        let place = place.ok_or(StoreError::Corrupt)?;
        let key = space.head(&place.subject, &place.predicate, claim_id);
        let mut head: Head = self.get(KNOWLEDGE, &key)?.ok_or(StoreError::Corrupt)?;
        head.cardinality = None;
        self.put(batch, KNOWLEDGE, &key, &head)
    }

    /// Drops the names of the claim if it has no version left. The caller must hold the
    /// coordinator lock.
    fn forget_claim(&self, space: Space<'_>, claim_id: Uuid) -> Result<(), StoreError> {
        let Space { tenant, .. } = space;
        for kind in [Kind::Known, Kind::ClosedByStart, Kind::ClosedByEnd] {
            let prefix = space.versions(kind, claim_id).into_bytes();
            let mode = IteratorMode::From(&prefix, Direction::Forward);
            let first = self.db.iterator_cf(self.family(KNOWLEDGE)?, mode).next().transpose()?;
            if first.is_some_and(|(key, _)| key.starts_with(&prefix)) {
                return Ok(());
            }
        }
        let key = place_key(tenant, claim_id);
        let Some(place) = self.get::<super::Place>(KNOWLEDGE, &key)? else { return Ok(()) };
        let head = space.head(&place.subject, &place.predicate, claim_id);
        let revision = self.get::<Head>(KNOWLEDGE, &head)?.map_or(0, |head| head.revision);
        let mut batch = WriteBatch::default();
        self.delete(&mut batch, KNOWLEDGE, &head)?;
        self.delete(&mut batch, KNOWLEDGE, &key)?;
        self.put(&mut batch, KNOWLEDGE, &last_revision_key(tenant, claim_id), &revision)?;
        let sequence = self.advance(&mut batch, &sequence_key(tenant), 1)?;
        self.log_change(&mut batch, tenant, sequence, LogEntry::Claim { claim_id })?;
        self.commit(batch)
    }

    /// Removes the hashes of requests that rested only on erased events, and the lists
    /// of what rested on this one.
    pub(crate) fn forget_dependents(
        &self, batch: &mut WriteBatch, tenant: Uuid, scope: &ScopePath, event_id: Uuid,
    ) -> Result<(), StoreError> {
        let prefix = dependent_keys(tenant, event_id).into_bytes();
        for (listed, key) in self.scan::<String>(KNOWLEDGE, &prefix)? {
            let receipt_key = Space { tenant, scope }.receipt(&key);
            if let Some(receipt) = self.get::<Receipt>(KNOWLEDGE, &receipt_key)?
                && self.is_receipt_erased(tenant, &receipt)?
            {
                let receipt = Receipt { fingerprint: None, ..receipt };
                self.put(batch, KNOWLEDGE, &receipt_key, &receipt)?;
            }
            self.delete(batch, KNOWLEDGE, &listed)?;
        }
        let prefix = dependents(tenant, event_id).into_bytes();
        for (listed, _) in self.scan::<bool>(KNOWLEDGE, &prefix)? {
            self.delete(batch, KNOWLEDGE, &listed)?;
        }
        Ok(())
    }

    /// Whether all that the request rested on is erased.
    pub(super) fn is_receipt_erased(
        &self, tenant: Uuid, receipt: &Receipt,
    ) -> Result<bool, StoreError> {
        for source in &receipt.sources {
            if !self.is_erased(tenant, *source)? {
                return Ok(false);
            }
        }
        Ok(!receipt.sources.is_empty())
    }

    /// Leaves out what erased events were the only source of, before it is purged.
    /// Returns whether there was any.
    pub(super) fn leave_out_erased(
        &self, view: &Snapshot<'_>, tenant: Uuid, versions: &mut Vec<(Version, usize)>,
    ) -> Result<bool, StoreError> {
        let mut sources = Sources::new(|event_id| self.is_erased_at(view, tenant, event_id));
        let mut hidden = false;
        for (version, size) in std::mem::take(versions) {
            match sources.rest(version)? {
                Rest::All(version) | Rest::Part(version) => versions.push((version, size)),
                Rest::Nothing => hidden = true,
            }
        }
        Ok(hidden)
    }
}

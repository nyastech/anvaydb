//! Facts in an export, with every version that was ever known.

use anvay_core::{ScopePath, Version, check_value};
use rocksdb::WriteBatch;
use uuid::Uuid;

use super::purge::last_revision_key;
use super::{Head, Place, Receipt, Recorded, Space, place_key};
use crate::keys::{KNOWLEDGE, Kind};
use crate::portable::{
    ClaimRecord, FactKeyRecord, ForgottenRecord, Outlet, Record, VersionPlace, VersionRecord,
    first_scope, last_text,
};
use crate::{Store, StoreError};

/// Two numbers of a key, or none if it does not have exactly them.
fn numbers(key: &[u8]) -> Option<(u64, u64)> {
    let (first, rest) = key.split_first_chunk()?;
    Some((u64::from_be_bytes(*first), u64::from_be_bytes(rest.try_into().ok()?)))
}

fn last_id(key: &[u8]) -> Result<Uuid, StoreError> {
    Ok(Uuid::from_bytes(*key.last_chunk().ok_or(StoreError::Corrupt)?))
}

impl Outlet<'_> {
    pub(crate) fn facts(&mut self) -> Result<(), StoreError> {
        self.require_heads()?;
        self.claims()?;
        self.versions()?;
        self.fact_keys()?;
        self.read(KNOWLEDGE, Kind::LastRevision, |out, key, revision| {
            out.put(Record::Forgotten(ForgottenRecord { claim_id: last_id(key)?, revision }))
        })
    }

    fn claims(&mut self) -> Result<(), StoreError> {
        self.read(KNOWLEDGE, Kind::Claim, |out, key, head: Head| {
            let (scope, rest) = first_scope(key)?;
            let Head { claim, cardinality, revision, sequence, .. } = head;
            let Head { verified_sequence, created_at, recorded_at, .. } = head;
            out.put(Record::Claim(ClaimRecord {
                claim_id: last_id(rest)?,
                scope,
                claim,
                cardinality,
                revision,
                sequence,
                verified_sequence,
                created_at,
                recorded_at,
            }))
        })
    }

    fn versions(&mut self) -> Result<(), StoreError> {
        self.read(KNOWLEDGE, Kind::Known, |out, key, version: Version| {
            let (_, rest) = first_scope(key)?;
            let (claim_id, place) = rest.split_first_chunk().ok_or(StoreError::Corrupt)?;
            let place = place.try_into().map_err(|_| StoreError::Corrupt)?;
            let place = VersionPlace::Known(u64::from_be_bytes(place));
            out.version(Uuid::from_bytes(*claim_id), place, version)
        })?;
        // Each closed version is stored twice, and once is enough.
        self.read(KNOWLEDGE, Kind::ClosedByStart, |out, key, version: Version| {
            let (_, rest) = first_scope(key)?;
            let (claim_id, rest) = rest.split_first_chunk().ok_or(StoreError::Corrupt)?;
            let number = rest.last_chunk::<16>().and_then(|number| numbers(number));
            let (change, ordinal) = number.ok_or(StoreError::Corrupt)?;
            let place = VersionPlace::Closed { change, ordinal };
            out.version(Uuid::from_bytes(*claim_id), place, version)
        })
    }

    fn fact_keys(&mut self) -> Result<(), StoreError> {
        self.read(KNOWLEDGE, Kind::FactReceipt, |out, key, receipt: Receipt| {
            let (scope, rest) = first_scope(key)?;
            let Receipt { actor, fingerprint: request, recorded, sources } = receipt;
            let Recorded { claim_id, revision, recorded_at, .. } = recorded;
            out.put(Record::FactKey(FactKeyRecord {
                scope,
                key: last_text(rest)?,
                actor,
                request,
                claim_id,
                revision,
                recorded_at,
                sources,
            }))
        })
    }

    fn version(
        &mut self, claim_id: Uuid, place: VersionPlace, version: Version,
    ) -> Result<(), StoreError> {
        self.put(Record::Version(Box::new(VersionRecord { claim_id, place, version })))
    }

    /// Fails if the state of a claim is lost. Nothing else would tell.
    fn require_heads(&mut self) -> Result<(), StoreError> {
        self.read(KNOWLEDGE, Kind::ClaimPlace, |out, key, place: Place| {
            let space = Space { tenant: out.tenant, scope: &place.scope };
            let head = space.head(&place.subject, &place.predicate, last_id(key)?);
            let head = out.view.get_pinned_cf(out.store.family(KNOWLEDGE)?, head)?;
            head.map(|_| ()).ok_or(StoreError::Inconsistent("a claim is missing"))
        })
    }
}

impl Store {
    /// Whether it is known for all facts of the tenant which events they rest on.
    pub(crate) fn are_facts_listed(&self, tenant: Uuid) -> Result<bool, StoreError> {
        let all = !self.unlisted.load(std::sync::atomic::Ordering::Relaxed);
        Ok(all && !self.has_any(KNOWLEDGE, Kind::UnknownSources, tenant)?)
    }

    pub(crate) fn import_claim(
        &self, batch: &mut WriteBatch, tenant: Uuid, record: &ClaimRecord,
    ) -> Result<(), StoreError> {
        let ClaimRecord { claim_id, scope, claim, .. } = record.clone();
        claim.validate()?;
        record.created_at.to_rfc3339()?;
        record.recorded_at.to_rfc3339()?;
        if claim.id(&scope) != claim_id {
            return Err(StoreError::Inconsistent("a claim has the ID of another"));
        }
        let space = Space { tenant, scope: &scope };
        let key = space.head(&claim.subject, &claim.predicate, claim_id);
        let (subject, predicate) = (claim.subject.clone(), claim.predicate.clone());
        let head = Head {
            claim,
            cardinality: record.cardinality,
            revision: record.revision,
            sequence: record.sequence,
            verified_sequence: record.verified_sequence,
            created_at: record.created_at,
            recorded_at: record.recorded_at,
        };
        self.put(batch, KNOWLEDGE, &key, &head)?;
        let place = Place { scope: scope.clone(), subject, predicate };
        self.put(batch, KNOWLEDGE, &place_key(tenant, claim_id), &place)
    }

    pub(crate) fn import_version(
        &self, batch: &mut WriteBatch, tenant: Uuid, record: &VersionRecord,
    ) -> Result<(), StoreError> {
        let VersionRecord { claim_id, place, version } = record;
        let of: Option<Place> = self.get(KNOWLEDGE, &place_key(tenant, *claim_id))?;
        let of = of.ok_or(StoreError::Inconsistent("a version names no claim"))?;
        let space = Space { tenant, scope: &of.scope };
        check_value(&version.value)?;
        version.valid.validate()?;
        version.recorded.validate()?;
        for basis in std::iter::once(&version.basis).chain(&version.closed_by) {
            basis.validate()?;
            self.require_sources(space, &basis.sources)?;
            // The key of the request comes with its own record.
            self.list_sources(batch, space, &basis.sources, *claim_id, None)?;
        }
        match place {
            VersionPlace::Known(place) => {
                if version.recorded.to.is_some() {
                    return Err(StoreError::Inconsistent("a version is known, but has ended"));
                }
                let key = space.versions(Kind::Known, *claim_id).number(*place);
                self.put(batch, KNOWLEDGE, &key.into_bytes(), version)
            }
            VersionPlace::Closed { change, ordinal } => {
                self.put_closed(batch, space, *claim_id, (*change, *ordinal), version)
            }
        }
    }

    fn require_sources(&self, space: Space<'_>, sources: &[Uuid]) -> Result<(), StoreError> {
        for source in sources {
            if self.location(space.tenant, *source)?.is_none_or(|at| at.scope != *space.scope) {
                return Err(StoreError::Inconsistent("a fact names no event of its scope"));
            }
        }
        Ok(())
    }

    pub(crate) fn import_fact_key(
        &self, batch: &mut WriteBatch, tenant: Uuid, record: &FactKeyRecord,
    ) -> Result<(), StoreError> {
        let FactKeyRecord { scope, key, claim_id, sources, .. } = record;
        let space = Space { tenant, scope };
        for source in sources {
            if !self.was_event_of(tenant, scope, *source)? {
                return Err(StoreError::Inconsistent("a key of a fact names no event"));
            }
            // As after the purge of an erased one.
            if !self.is_erased(tenant, *source)? {
                self.list_sources(batch, space, &[*source], *claim_id, Some(key))?;
            }
        }
        let recorded = Recorded {
            claim_id: *claim_id,
            revision: record.revision,
            recorded_at: record.recorded_at,
            replayed: false,
        };
        let (actor, fingerprint) = (record.actor.clone(), record.request);
        let receipt = Receipt { actor, fingerprint, recorded, sources: sources.clone() };
        self.put(batch, KNOWLEDGE, &space.receipt(key), &receipt)
    }

    pub(crate) fn import_forgotten(
        &self, batch: &mut WriteBatch, tenant: Uuid, record: &ForgottenRecord,
    ) -> Result<(), StoreError> {
        let key = last_revision_key(tenant, record.claim_id);
        self.put(batch, KNOWLEDGE, &key, &record.revision)
    }

    /// Notes the newest change of a fact of this scope.
    pub(crate) fn mark_facts(
        &self, batch: &mut WriteBatch, tenant: Uuid, scope: &ScopePath, sequence: u64,
    ) -> Result<(), StoreError> {
        let key = Space { tenant, scope }.key(Kind::NewestFactInScope).into_bytes();
        self.put(batch, KNOWLEDGE, &key, &sequence)
    }
}

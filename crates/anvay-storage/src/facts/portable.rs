//! Facts in an export, with every version that was ever known.

use anvay_core::{Claim, ScopePath, Span, Version, check_value};
use rocksdb::WriteBatch;
use uuid::Uuid;

use super::purge::last_revision_key;
use super::{Head, Place, Receipt, Recorded, Space, place_key};
use crate::capture::location_key;
use crate::keys::{EVENTS, KNOWLEDGE, Kind};
use crate::portable::{
    ClaimRecord, FactKeyRecord, ForgottenRecord, Outlet, Record, VersionPlace, VersionRecord,
    first_scope, last_text, require_key,
};
use crate::records::{Change, EventLocation};
use crate::{Store, StoreError};

/// Two numbers of a key, or none if it does not have exactly them.
fn numbers(key: &[u8]) -> Option<(u64, u64)> {
    let (first, rest) = key.split_first_chunk()?;
    Some((u64::from_be_bytes(*first), u64::from_be_bytes(rest.try_into().ok()?)))
}

fn last_id(key: &[u8]) -> Result<Uuid, StoreError> {
    Ok(Uuid::from_bytes(*key.last_chunk().ok_or(StoreError::Corrupt)?))
}

/// Fails for a claim that no request could have made.
fn check_claim(record: &ClaimRecord) -> Result<(), StoreError> {
    record.claim.validate()?;
    record.created_at.to_rfc3339()?;
    record.recorded_at.to_rfc3339()?;
    if record.claim.id(&record.scope) == record.claim_id {
        return Ok(());
    }
    Err(StoreError::Inconsistent("a claim has the ID of another"))
}

fn check_version(place: VersionPlace, version: &Version) -> Result<(), StoreError> {
    let is_known = matches!(place, VersionPlace::Known(_));
    if is_known != version.recorded.to.is_none() {
        return Err(StoreError::Inconsistent("a version is known, but has ended, or the reverse"));
    }
    check_value(&version.value)?;
    version.valid.validate()?;
    version.recorded.validate()?;
    for basis in std::iter::once(&version.basis).chain(&version.closed_by) {
        basis.validate()?;
    }
    Ok(())
}

impl Outlet<'_> {
    pub(crate) fn facts(&mut self) -> Result<(), StoreError> {
        self.require_heads()?;
        self.claims()?;
        self.versions()?;
        self.fact_keys()?;
        let newest = self.store.newest_change(self.tenant)?;
        self.read(KNOWLEDGE, Kind::LastRevision, |out, key, revision| {
            if revision > newest {
                return Err(StoreError::Inconsistent("a claim changed more often than the log"));
            }
            out.put(Record::Forgotten(ForgottenRecord { claim_id: last_id(key)?, revision }))
        })
    }

    fn claims(&mut self) -> Result<(), StoreError> {
        self.read(KNOWLEDGE, Kind::Claim, |out, key, head: Head| {
            let (scope, rest) = first_scope(key)?;
            let Head { claim, cardinality, revision, sequence, .. } = head;
            let Head { verified_sequence, created_at, recorded_at, .. } = head;
            // Each revision has an entry in the log.
            if revision.max(verified_sequence) > sequence || created_at > recorded_at {
                return Err(StoreError::Inconsistent("the numbers of a claim do not fit"));
            }
            let claim_id = last_id(rest)?;
            out.require_versions(&scope, claim_id)?;
            out.require_change(sequence, &[Change::Claim { claim_id }])?;
            let record = ClaimRecord {
                claim_id,
                scope,
                claim,
                cardinality,
                revision,
                sequence,
                verified_sequence,
                created_at,
                recorded_at,
            };
            check_claim(&record)?;
            let space = Space { tenant: out.tenant, scope: &record.scope };
            let Claim { subject, predicate, .. } = &record.claim;
            require_key(key, &space.head(subject, predicate, claim_id))?;
            out.put(Record::Claim(record))
        })
    }

    fn versions(&mut self) -> Result<(), StoreError> {
        self.read(KNOWLEDGE, Kind::Known, |out, key, version: Version| {
            let (scope, rest) = first_scope(key)?;
            let (claim_id, place) = rest.split_first_chunk().ok_or(StoreError::Corrupt)?;
            let place = place.try_into().map_err(|_| StoreError::Corrupt)?;
            let place = VersionPlace::Known(u64::from_be_bytes(place));
            out.version(&scope, Uuid::from_bytes(*claim_id), place, version)
        })?;
        // Each closed version is stored twice, and once is enough. But both have to be there,
        // or answers about the past would differ from those of the export.
        self.closed(Kind::ClosedByEnd, |_, _, _, _| Ok(()))?;
        self.closed(Kind::ClosedByStart, |out, (scope, claim_id), (change, ordinal), version| {
            out.version(scope, claim_id, VersionPlace::Closed { change, ordinal }, version)
        })
    }

    /// Passes the closed versions of one order, once each is known to be in the other too.
    fn closed(
        &mut self, kind: Kind,
        mut each: impl FnMut(
            &mut Self,
            (&ScopePath, Uuid),
            (u64, u64),
            Version,
        ) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        self.read(KNOWLEDGE, kind, |out, key, version: Version| {
            let (scope, rest) = first_scope(key)?;
            let (claim_id, rest) = rest.split_first_chunk().ok_or(StoreError::Corrupt)?;
            let number = rest.last_chunk::<16>().and_then(|number| numbers(number));
            let (claim_id, number) =
                (Uuid::from_bytes(*claim_id), number.ok_or(StoreError::Corrupt)?);
            // Before its times are used to find it.
            check_version(VersionPlace::Closed { change: number.0, ordinal: number.1 }, &version)?;
            let space = Space { tenant: out.tenant, scope: &scope };
            let both = space.closed(claim_id, number, &version)?;
            if !both.iter().any(|expected| require_key(key, expected).is_ok()) {
                return Err(StoreError::Inconsistent("a version is in the place of another"));
            }
            for key in both {
                let same: Option<Version> = out.store.get_at(out.view, KNOWLEDGE, &key)?;
                if same.as_ref() != Some(&version) {
                    return Err(StoreError::Inconsistent("a version is missing"));
                }
            }
            each(out, (&scope, claim_id), number, version)
        })
    }

    fn fact_keys(&mut self) -> Result<(), StoreError> {
        self.read(KNOWLEDGE, Kind::DependentKey, |out, listed, key: String| {
            let source = Uuid::from_bytes(*listed.first_chunk().ok_or(StoreError::Corrupt)?);
            let source = location_key(out.tenant, source);
            let source: Option<EventLocation> = out.store.get_at(out.view, EVENTS, &source)?;
            let scope = source.ok_or(StoreError::Inconsistent("a source is missing"))?.scope;
            let receipt = Space { tenant: out.tenant, scope: &scope }.receipt(&key);
            out.require(KNOWLEDGE, &receipt, "the key of a fact is missing")
        })?;
        self.read(KNOWLEDGE, Kind::FactReceipt, |out, key, receipt: Receipt| {
            let (scope, rest) = first_scope(key)?;
            let Receipt { actor, fingerprint, recorded, sources } = receipt;
            let mut is_erased = !sources.is_empty();
            for source in &sources {
                out.require_source(&scope, *source, true)?;
                is_erased &= out.store.is_erased_at(out.view, out.tenant, *source)?;
            }
            if fingerprint.is_none() && !is_erased {
                return Err(StoreError::Inconsistent("the key of a fact is for no request"));
            }
            // As after an erasure that could read all that it had to.
            let request = fingerprint.filter(|_| !is_erased);
            let Recorded { claim_id, revision, recorded_at, .. } = recorded;
            out.require_revision(claim_id, revision, &scope)?;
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
        &mut self, scope: &ScopePath, claim_id: Uuid, place: VersionPlace, version: Version,
    ) -> Result<(), StoreError> {
        check_version(place, &version)?;
        let of = place_key(self.tenant, claim_id);
        let of: Option<Place> = self.store.get_at(self.view, KNOWLEDGE, &of)?;
        let of = of.filter(|of| of.scope == *scope);
        let of = of.ok_or(StoreError::Inconsistent("a version names no claim"))?;
        let head = Space { tenant: self.tenant, scope }.head(&of.subject, &of.predicate, claim_id);
        let head: Option<Head> = self.store.get_at(self.view, KNOWLEDGE, &head)?;
        let head = head.ok_or(StoreError::Inconsistent("a claim is missing"))?;
        // No question about the past looks outside of these.
        let Span { from, to } = version.recorded;
        if from < head.created_at || to.unwrap_or(from) > head.recorded_at {
            return Err(StoreError::Inconsistent(
                "a version is from outside the time of its claim",
            ));
        }
        for basis in std::iter::once(&version.basis).chain(&version.closed_by) {
            for source in &basis.sources {
                self.require_source(scope, *source, false)?;
            }
        }
        self.put(Record::Version(Box::new(VersionRecord { claim_id, place, version })))
    }

    /// Fails if the state of a claim is lost. Nothing else would tell.
    fn require_heads(&mut self) -> Result<(), StoreError> {
        self.read(KNOWLEDGE, Kind::ClaimPlace, |out, key, place: Place| {
            let space = Space { tenant: out.tenant, scope: &place.scope };
            let head = space.head(&place.subject, &place.predicate, last_id(key)?);
            out.require(KNOWLEDGE, &head, "a claim is missing")
        })
    }

    /// Fails if a claim of the log is neither there nor known to be gone.
    pub(crate) fn require_claim(&self, claim_id: Uuid) -> Result<(), StoreError> {
        if self.has(KNOWLEDGE, &place_key(self.tenant, claim_id))? {
            return Ok(());
        }
        let gone = last_revision_key(self.tenant, claim_id);
        self.require(KNOWLEDGE, &gone, "a claim or its last revision is missing")
    }

    /// Fails unless a claim of this scope had this revision once, since that is what a repeated
    /// request is told.
    pub(crate) fn require_revision(
        &self, claim_id: Uuid, revision: Option<u64>, scope: &ScopePath,
    ) -> Result<(), StoreError> {
        let Self { store, view, tenant, .. } = *self;
        let place: Option<Place> = store.get_at(view, KNOWLEDGE, &place_key(tenant, claim_id))?;
        let last = if let Some(place) = place.filter(|place| place.scope == *scope) {
            let space = Space { tenant, scope };
            let head = space.head(&place.subject, &place.predicate, claim_id);
            store.get_at(view, KNOWLEDGE, &head)?.map(|head: Head| head.revision)
        } else {
            store.get_at(view, KNOWLEDGE, &last_revision_key(tenant, claim_id))?
        };
        if last.is_some_and(|last| revision.is_none_or(|revision| (1..=last).contains(&revision))) {
            return Ok(());
        }
        Err(StoreError::Inconsistent("a request made no such revision"))
    }

    /// Fails for a claim without any version, since the last one takes the claim with it.
    fn require_versions(&self, scope: &ScopePath, claim_id: Uuid) -> Result<(), StoreError> {
        let space = Space { tenant: self.tenant, scope };
        for kind in [Kind::Known, Kind::ClosedByStart] {
            if self.has_under(KNOWLEDGE, &space.versions(kind, claim_id).into_bytes())? {
                return Ok(());
            }
        }
        Err(StoreError::Inconsistent("a claim has no version"))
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
        check_claim(record)?;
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
        check_version(*place, version)?;
        for basis in std::iter::once(&version.basis).chain(&version.closed_by) {
            self.require_sources(space, &basis.sources)?;
            // The key of the request comes with its own record.
            self.list_sources(batch, space, &basis.sources, *claim_id, None)?;
        }
        match place {
            VersionPlace::Known(place) => {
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

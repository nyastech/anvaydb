//! Lists what rests on each event, once, for facts that an earlier version stored.

use std::sync::atomic::Ordering;

use anvay_core::{ScopePath, Timestamp, Version};
use rocksdb::{Direction, IteratorMode, Snapshot, WriteBatch};
use uuid::Uuid;

use super::purge::{dependent_keys, dependents, unknown_sources};
use super::{Head, Place, Receipt, Recorded, Space, place_key};
use crate::keys::{DEPENDENTS_LISTED, KNOWLEDGE, Key, Kind, META};
use crate::records::decode;
use crate::{Store, StoreError};

/// Entries in one write.
const LISTED_PER_WRITE: usize = 10_000;

/// The tenant, the scope, and what follows them.
fn parts(key: &[u8]) -> Option<(Uuid, &[u8], &[u8])> {
    let (tenant, rest) = key.get(1..)?.split_first_chunk()?;
    let (scope, rest) = text(rest)?;
    Some((Uuid::from_bytes(*tenant), scope, rest))
}

/// A text as [`Key::text`] writes it, and what follows.
fn text(key: &[u8]) -> Option<(&[u8], &[u8])> {
    let (length, rest) = key.split_first_chunk()?;
    rest.split_at_checked(usize::try_from(u32::from_be_bytes(*length)).ok()?)
}

impl Store {
    pub(crate) fn list_dependents(&self) -> Result<(), StoreError> {
        if self.get::<bool>(META, DEPENDENTS_LISTED)?.is_some() {
            return Ok(());
        }
        // A closed version is stored twice, and only one of them may be damaged.
        let listed = [Kind::Known, Kind::ClosedByStart, Kind::ClosedByEnd]
            .into_iter()
            .try_for_each(|kind| self.list_versions(kind))
            .and_then(|()| self.complete_receipts());
        match listed {
            // Nothing can be erased until this has worked. All else can go on.
            Err(error) if error.is_damage() => {
                tracing::error!(%error, "the facts that rest on events cannot be listed");
                self.unlisted.store(true, Ordering::Relaxed);
                Ok(())
            }
            listed => {
                listed?;
                let mut batch = WriteBatch::default();
                self.put(&mut batch, META, DEPENDENTS_LISTED, &true)?;
                self.write_listed(&mut batch, 1)
            }
        }
    }

    /// Writes the batch once it has this many entries.
    fn write_listed(&self, batch: &mut WriteBatch, least: usize) -> Result<(), StoreError> {
        if batch.len() < least {
            return Ok(());
        }
        let _guard = self.begin()?;
        self.commit(std::mem::take(batch))
    }

    fn list_versions(&self, kind: Kind) -> Result<(), StoreError> {
        let prefix = Key::global(kind).into_bytes();
        let mode = IteratorMode::From(&prefix, Direction::Forward);
        let mut batch = WriteBatch::default();
        for entry in self.db.iterator_cf(self.family(KNOWLEDGE)?, mode) {
            let (key, value) = entry?;
            if !key.starts_with(&prefix) {
                break;
            }
            let (tenant, scope, rest) = parts(&key).ok_or(StoreError::Corrupt)?;
            let claim_id = Uuid::from_bytes(*rest.first_chunk().ok_or(StoreError::Corrupt)?);
            let Ok(Version { basis, closed_by, .. }) = decode(&value) else {
                // It may rest on any event of its scope. No answer can show it either.
                tracing::error!(%claim_id, "a version is damaged, so its sources are unknown");
                let scope = std::str::from_utf8(scope).map_err(|_| StoreError::Corrupt)?;
                let key = unknown_sources(tenant, scope).into_bytes();
                self.put(&mut batch, KNOWLEDGE, &key, &true)?;
                self.write_listed(&mut batch, LISTED_PER_WRITE)?;
                continue;
            };
            for source in basis.sources.iter().chain(closed_by.iter().flat_map(|by| &by.sources)) {
                let key = dependents(tenant, *source).fixed(claim_id.as_bytes());
                self.put(&mut batch, KNOWLEDGE, &key.into_bytes(), &true)?;
            }
            self.write_listed(&mut batch, LISTED_PER_WRITE)?;
        }
        self.write_listed(&mut batch, 1)
    }

    /// Adds the sources to the receipts, or a late retry could not be told from one whose
    /// fact is still there.
    fn complete_receipts(&self) -> Result<(), StoreError> {
        let prefix = Key::global(Kind::FactReceipt).into_bytes();
        let mode = IteratorMode::From(&prefix, Direction::Forward);
        let view = self.db.snapshot();
        let mut batch = WriteBatch::default();
        for entry in view.iterator_cf(self.family(KNOWLEDGE)?, mode) {
            let (key, value) = entry?;
            if !key.starts_with(&prefix) {
                break;
            }
            let (tenant, scope, rest) = parts(&key).ok_or(StoreError::Corrupt)?;
            let string = |text| std::str::from_utf8(text).map_err(|_| StoreError::Corrupt);
            let named = string(text(rest).ok_or(StoreError::Corrupt)?.0)?;
            let scope = ScopePath::parse(string(scope)?).map_err(|_| StoreError::Corrupt)?;
            let Ok(receipt) = decode::<Receipt>(&value) else {
                // A retry with its key fails, so it gives nothing away.
                tracing::error!("a receipt is damaged, so its sources are unknown");
                continue;
            };
            if !receipt.sources.is_empty() {
                continue;
            }
            let sources = match self.sources_of(&view, Space { tenant, scope: &scope }, &receipt) {
                Err(error) if error.is_damage() => {
                    // An erasure of what the damaged version rests on does not complete.
                    tracing::error!(%error, "the sources of a receipt cannot be read");
                    continue;
                }
                sources => sources?,
            };
            for source in &sources {
                let listed = dependent_keys(tenant, *source).text(named).into_bytes();
                self.put(&mut batch, KNOWLEDGE, &listed, &named)?;
            }
            if sources.is_empty() {
                continue;
            }
            self.put(&mut batch, KNOWLEDGE, &key, &Receipt { sources, ..receipt })?;
            self.write_listed(&mut batch, LISTED_PER_WRITE)?;
        }
        self.write_listed(&mut batch, 1)
    }

    /// When the claim first and last changed.
    fn changed(
        &self, space: Space<'_>, claim_id: Uuid,
    ) -> Result<(Timestamp, Timestamp), StoreError> {
        let place: Option<Place> = self.get(KNOWLEDGE, &place_key(space.tenant, claim_id))?;
        let place = place.ok_or(StoreError::Corrupt)?;
        let head = space.head(&place.subject, &place.predicate, claim_id);
        let head: Head = self.get(KNOWLEDGE, &head)?.ok_or(StoreError::Corrupt)?;
        Ok((head.created_at, head.recorded_at))
    }

    /// What the change that made this receipt named as its sources.
    fn sources_of(
        &self, view: &Snapshot<'_>, space: Space<'_>, receipt: &Receipt,
    ) -> Result<Vec<Uuid>, StoreError> {
        let Recorded { claim_id, recorded_at: at, .. } = receipt.recorded;
        let changed = match self.changed(space, claim_id) {
            // An erasure need not notice this damage. It only takes longer to search all.
            Err(error) if error.is_damage() => {
                (Timestamp::from_micros(i64::MIN), Timestamp::from_micros(i64::MAX))
            }
            changed => changed?,
        };
        let (mut closing, mut adding) = (None, None);
        if let Some(before) = at.as_micros().checked_sub(1).map(Timestamp::from_micros) {
            self.closed_at(view, space, claim_id, before, changed, |version, _| {
                if version.recorded.to == Some(at) {
                    closing = version.closed_by;
                }
            })?;
        }
        // What is left of a version that it closed has the basis of that version. So what
        // it added names its sources only if it closed none.
        if closing.is_none() {
            let mut add = |version: Version| {
                if version.recorded.from == at {
                    adding = Some(version.basis);
                }
            };
            self.known(space, claim_id)?.into_iter().for_each(|(_, version)| add(version));
            self.closed_at(view, space, claim_id, at, changed, |version, _| add(version))?;
        }
        Ok(closing.or(adding).map_or_else(Vec::new, |basis| basis.sources))
    }
}

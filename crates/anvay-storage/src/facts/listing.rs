//! Lists what rests on each event, once, for facts that an earlier version stored.

use std::collections::HashMap;
use std::sync::atomic::Ordering;

use anvay_core::{Timestamp, Version};
use rocksdb::{Direction, IteratorMode, WriteBatch};
use uuid::Uuid;

use super::Receipt;
use super::purge::{dependent_keys, dependents};
use crate::keys::{DEPENDENTS_LISTED, KNOWLEDGE, Key, Kind, META};
use crate::records::decode;
use crate::{Store, StoreError};

/// Entries in one write.
const LISTED_PER_WRITE: usize = 10_000;

/// The sources of each change of a claim that named some, by when it became known.
type Changes = HashMap<(Uuid, Timestamp), Vec<Uuid>>;

/// The tenant, and what follows it and the scope.
fn parts(key: &[u8]) -> Option<(Uuid, &[u8])> {
    let (tenant, rest) = key.get(1..)?.split_first_chunk()?;
    let (_, rest) = text(rest)?;
    Some((Uuid::from_bytes(*tenant), rest))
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
        let mut changes = Changes::new();
        // A closed version is stored twice, and only one of them may be damaged.
        let listed = [Kind::Known, Kind::ClosedByStart, Kind::ClosedByEnd]
            .into_iter()
            .try_for_each(|kind| self.list_versions(kind, &mut changes))
            .and_then(|()| self.complete_receipts(&changes));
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

    fn list_versions(&self, kind: Kind, changes: &mut Changes) -> Result<(), StoreError> {
        let prefix = Key::global(kind).into_bytes();
        let mode = IteratorMode::From(&prefix, Direction::Forward);
        let mut batch = WriteBatch::default();
        for entry in self.db.iterator_cf(self.family(KNOWLEDGE)?, mode) {
            let (key, value) = entry?;
            if !key.starts_with(&prefix) {
                break;
            }
            let (tenant, rest) = parts(&key).ok_or(StoreError::Corrupt)?;
            let claim_id = Uuid::from_bytes(*rest.first_chunk().ok_or(StoreError::Corrupt)?);
            let Ok(Version { recorded, basis, closed_by, .. }) = decode(&value) else {
                // No answer can show it either.
                tracing::error!(%claim_id, "a version is damaged, so its sources are unknown");
                continue;
            };
            let bases = [Some((recorded.from, basis)), recorded.to.zip(closed_by)];
            for (known_from, basis) in bases.into_iter().flatten() {
                for source in &basis.sources {
                    let key = dependents(tenant, *source).fixed(claim_id.as_bytes());
                    self.put(&mut batch, KNOWLEDGE, &key.into_bytes(), &true)?;
                }
                if !basis.sources.is_empty() {
                    changes.insert((claim_id, known_from), basis.sources);
                }
            }
            self.write_listed(&mut batch, LISTED_PER_WRITE)?;
        }
        self.write_listed(&mut batch, 1)
    }

    /// Adds the sources to the receipts, or a late retry could not be told from one whose
    /// fact is still there.
    fn complete_receipts(&self, changes: &Changes) -> Result<(), StoreError> {
        let prefix = Key::global(Kind::FactReceipt).into_bytes();
        let mode = IteratorMode::From(&prefix, Direction::Forward);
        let mut batch = WriteBatch::default();
        for entry in self.db.iterator_cf(self.family(KNOWLEDGE)?, mode) {
            let (key, value) = entry?;
            if !key.starts_with(&prefix) {
                break;
            }
            let (tenant, rest) = parts(&key).ok_or(StoreError::Corrupt)?;
            let named = text(rest).and_then(|(name, _)| std::str::from_utf8(name).ok());
            let named = named.ok_or(StoreError::Corrupt)?;
            let Ok(receipt) = decode::<Receipt>(&value) else {
                // A retry with its key fails, so it gives nothing away.
                tracing::error!("a receipt is damaged, so its sources are unknown");
                continue;
            };
            let change = (receipt.recorded.claim_id, receipt.recorded.recorded_at);
            let Some(sources) = changes.get(&change) else { continue };
            for source in sources {
                let listed = dependent_keys(tenant, *source).text(named).into_bytes();
                self.put(&mut batch, KNOWLEDGE, &listed, &named)?;
            }
            let receipt = Receipt { sources: sources.clone(), ..receipt };
            self.put(&mut batch, KNOWLEDGE, &key, &receipt)?;
            self.write_listed(&mut batch, LISTED_PER_WRITE)?;
        }
        self.write_listed(&mut batch, 1)
    }
}

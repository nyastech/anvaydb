//! Makes a new store from an export.

use std::path::Path;

use anvay_core::Timestamp;
use anvay_storage::{Importer, Isolation, Options, Record, Section, Store};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::error::{damaged, refused};
use crate::files::{self, is_within, path_of};
use crate::{ExportError, Identities, Manifest};

/// What to change on the way.
#[derive(Default)]
pub struct Wanted {
    /// Another ID for the tenant.
    pub tenant: Option<Uuid>,
    pub identities: Identities,
    /// How to open the new store. It is isolated until it is complete, whatever this says.
    pub options: Options,
}

/// What was imported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Imported {
    pub store_id: Uuid,
    pub tenant: Uuid,
    pub events: usize,
}

/// How many records of each kind there are, and a sum of their hashes, which does not
/// depend on their order: that of the keys can change with a name.
#[derive(Default, PartialEq, Eq)]
struct Sums([(u64, u128); Section::ALL.len()]);

impl Sums {
    fn add(&mut self, record: &Record) -> Result<(), ExportError> {
        let hash = Sha256::digest(record.to_line()?);
        let hash = hash.first_chunk().map_or(0, |start| u128::from_be_bytes(*start));
        if let Some((count, sum)) = self.0.get_mut(record.section() as usize) {
            *count += 1;
            *sum = sum.wrapping_add(hash);
        }
        Ok(())
    }
}

/// Makes a store in an empty folder, or in one where an earlier import did not end. No server
/// opens it before every record was read back from it, and is the same as in the export.
///
/// # Errors
/// Fails without touching the folder if a file of the export is not as it was. If a
/// record does not fit to the others, or the disk is full, no server opens the folder.
pub fn import(
    from: &Path, data_dir: &Path, wanted: Wanted, now: Timestamp,
) -> Result<Imported, ExportError> {
    let Wanted { tenant, identities, options } = wanted;
    let manifest = Manifest::read(from)?;
    if is_within(data_dir, from)? {
        return Err(refused("the new store would be in the folder of the export"));
    }
    // What an earlier import has left is removed, and the export would go with it.
    if data_dir.try_exists()? && is_within(from, data_dir)? {
        return Err(refused("the export is in the folder of the new store"));
    }
    identities.check(&manifest.identities)?;
    for entry in &manifest.files {
        files::read(from, entry, |_, _| Ok(()))?;
    }
    let mut isolation = Isolation::begin(data_dir, Uuid::now_v7(), "import".to_owned())?;
    isolation.begin_empty()?;
    let store = Store::open(data_dir, Options { isolated: true, ..options })?;
    let tenant = tenant.unwrap_or(manifest.tenant);
    let put = fill(&store, tenant, from, &manifest, &identities, now)?;
    let mut found = Sums::default();
    let mut failed = None;
    store.export(tenant, |record| {
        failed = failed.take().or_else(|| found.add(&record).err());
        Ok(())
    })?;
    failed.map_or(Ok(()), Err)?;
    let counts = store.record_counts(tenant)?;
    if found != put || counts.jobs != counts.events {
        return Err(damaged("what was stored is not what the export has"));
    }
    let store_id = store.store_id();
    isolation.end(store)?;
    Ok(Imported { store_id, tenant, events: counts.events })
}

/// Adds every record, and returns their sums.
fn fill(
    store: &Store, tenant: Uuid, from: &Path, manifest: &Manifest, identities: &Identities,
    now: Timestamp,
) -> Result<Sums, ExportError> {
    let mut importer = Importer::new(store, tenant, now)?;
    let mut sums = Sums::default();
    for (section, entry) in Section::ALL.into_iter().zip(&manifest.files) {
        files::read(from, entry, |line, text| {
            let failed = |error| ExportError::Record { file: path_of(section), line, error };
            let mut record = section.parse(text).map_err(failed)?;
            for identity in record.identities() {
                identities.rename(&manifest.identities, identity)?;
            }
            sums.add(&record)?;
            importer.add(record).map_err(failed)
        })?;
    }
    importer.finish()?;
    Ok(sums)
}

//! Writes an export.

use std::fs::{self, File};
use std::path::Path;

use anvay_core::{Principal, Timestamp};
use anvay_storage::{Record, Section, Store, StoreError, create_private, sync_ancestors};
use uuid::Uuid;

use crate::error::refused;
use crate::files::{Lines, path_of};
use crate::{ExportError, Manifest};

const FIRST: Section = Section::Grants;

/// What was exported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exported {
    pub tenant: Uuid,
    pub events: u64,
    /// Of all files but the manifest.
    pub bytes: u64,
}

/// The only tenant, if none is named.
fn choose(store: &Store, wanted: Option<Uuid>) -> Result<Uuid, ExportError> {
    let tenants = store.tenants()?;
    match (wanted, tenants.as_slice()) {
        (Some(wanted), tenants) if tenants.contains(&wanted) => Ok(wanted),
        (Some(_), _) => Err(refused("the store has no such tenant")),
        (None, [only]) => Ok(*only),
        (None, []) => Err(refused("the store has no tenant")),
        (None, several) => {
            let ids: Vec<_> = several.iter().map(Uuid::to_string).collect();
            Err(refused(format!("name one of the tenants: {}", ids.join(", "))))
        }
    }
}

/// Makes the folder, which must be a new or empty one. Returns whether it is new.
fn prepare(folder: &Path) -> Result<bool, ExportError> {
    let is_new = !folder.try_exists()?;
    create_private(folder)?;
    if fs::read_dir(folder)?.next().is_some() {
        return Err(refused("the folder for the export is not empty"));
    }
    Ok(is_new)
}

/// Exports all of a tenant to an empty folder: the only one, if none is named. Only what
/// erasures had already hidden is changed in the store, which is purged first.
///
/// # Errors
/// Fails if a record is missing or damaged, or a file cannot be written. What is in the
/// folder then is removed.
pub fn export(
    store: &Store, tenant: Option<Uuid>, folder: &Path, now: Timestamp,
) -> Result<Exported, ExportError> {
    let folder = &std::path::absolute(folder)?;
    let tenant = choose(store, tenant)?;
    let is_new = prepare(folder)?;
    // Every export makes this file first, and only one of several can. So whoever has it may
    // also remove all others.
    let lines = match Lines::create(folder, FIRST) {
        Ok(lines) => lines,
        Err(error) => {
            if is_new {
                // Only if nothing is in it.
                let _ = fs::remove_dir(folder);
            }
            return Err(error.into());
        }
    };
    let done = write(store, tenant, folder, lines, now);
    if done.is_err() {
        clear(folder, is_new);
    }
    done
}

/// Removes what a failed export has written, and the first file last, since it keeps others out. If that fails too, there is still no manifest,
/// or a torn one, so that nothing imports it.
fn clear(folder: &Path, is_new: bool) {
    let names = Section::ALL.map(path_of);
    let all = names.iter().map(String::as_str).chain(["manifest.sha256", "manifest.json"]);
    for name in all.rev() {
        let _ = fs::remove_file(folder.join(name));
    }
    if is_new {
        let _ = fs::remove_dir(folder);
    }
}

fn write(
    store: &Store, tenant: Uuid, folder: &Path, mut lines: Lines, now: Timestamp,
) -> Result<Exported, ExportError> {
    let models = store.vector_models()?;
    let mut manifest = Manifest::new(store.store_id(), tenant, now, models);
    let mut others = Section::ALL.into_iter().filter(|section| *section != FIRST);
    let mut section = FIRST;
    let mut next = |lines: &mut Lines, files: &mut Vec<_>| -> Result<Option<Section>, StoreError> {
        let Some(next) = others.next() else { return Ok(None) };
        files.push(std::mem::replace(lines, Lines::create(folder, next)?).end()?);
        Ok(Some(next))
    };
    let Manifest { identities, files, .. } = &mut manifest;
    store.export(tenant, |mut record: Record| {
        while section < record.section() {
            section = next(&mut lines, files)?.unwrap_or(section);
        }
        let named = record.identities();
        let new = named.iter().filter(|name| !identities.contains::<Principal>(name));
        let new: Vec<Principal> = new.map(|name| (**name).clone()).collect();
        identities.extend(new);
        Ok(lines.write(record.to_line()?)?)
    })?;
    while next(&mut lines, files)?.is_some() {}
    files.push(lines.end()?);
    // The names of the files must be durable before the manifest says that they are there.
    File::open(folder)?.sync_all()?;
    manifest.write(folder)?;
    File::open(folder)?.sync_all()?;
    sync_ancestors(folder)?;
    let events = manifest.files.iter().find(|entry| entry.path == path_of(Section::Events));
    let bytes = manifest.files.iter().map(|entry| entry.bytes).sum();
    Ok(Exported { tenant, events: events.map_or(0, |entry| entry.records), bytes })
}

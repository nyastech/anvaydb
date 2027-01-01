//! Checkpoints in the place for them. Each has a folder, and counts once its manifest is there.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use anvay_core::Timestamp;
use anvay_storage::{Checkpoint, ControlHead, Store, StoreError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::runtime::Handle;
use uuid::Uuid;

use crate::place::{Place, Sum, Summing};
use crate::{BackupError, Places, blocking};

const VERSION: u32 = 1;
const MANIFEST: &str = "manifest.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct File {
    /// Where it belongs in a data directory.
    pub path: String,
    size: u64,
    sha256: String,
}

impl File {
    pub fn is(&self, sum: &Sum) -> bool {
        self.size == sum.size && self.sha256 == sum.sha256
    }

    /// Whether the path can only be one of a store.
    fn is_known(&self) -> bool {
        let name = self.path.strip_prefix("db/").unwrap_or("");
        let plain = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.');
        self.path == "FORMAT"
            || !name.is_empty() && !name.starts_with('.') && name.bytes().all(plain)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    version: u32,
    pub store_id: Uuid,
    pub checkpoint_id: Uuid,
    pub made_at: Timestamp,
    /// The version of the server that made it.
    server: String,
    /// The end of the ledger in it.
    pub head: ControlHead,
    pub files: Vec<File>,
}

/// A checkpoint that is complete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kept {
    pub id: Uuid,
    pub bytes: u64,
    /// Why older ones are still there that should be gone. This one counts all the same.
    pub not_deleted: Option<String>,
}

pub fn folder(store_id: Uuid, id: Uuid) -> String {
    format!("{store_id}/{id}")
}

fn fingerprint_key(store_id: Uuid, id: Uuid) -> String {
    format!("{store_id}/checkpoints/{id}.sha256")
}

fn fingerprint(manifest: &[u8]) -> String {
    let mut sum = Summing::new();
    sum.add(manifest);
    sum.sum().sha256
}

impl Manifest {
    /// To go on with a restore, also once the checkpoint is gone.
    pub fn to_details(&self) -> Result<String, StoreError> {
        serde_json::to_string(self).map_err(|_| StoreError::Corrupt)
    }

    pub fn from_details(details: &str) -> Result<Self, StoreError> {
        serde_json::from_str(details).map_err(|_| StoreError::Corrupt)
    }

    /// Fails unless it is as it was made, by what the place of the mark has about it. The
    /// hashes of the files are only as good as the manifest that they are in.
    pub async fn read(places: &Places, store_id: Uuid, id: Uuid) -> Result<Self, BackupError> {
        let place = backup(places)?;
        let key = format!("{}/{MANIFEST}", folder(store_id, id));
        let gone = || BackupError::NoCheckpoint(format!("checkpoint {id} is not there"));
        let bytes = place.read(&key).await?.ok_or_else(gone)?;
        let known = places.mark.read(&fingerprint_key(store_id, id)).await?;
        if known.is_none_or(|known| known != fingerprint(&bytes)) {
            let changed = "the place for the mark does not have the hash of this checkpoint";
            return Err(place.unexpected(format!("{key} cannot be trusted: {changed}")));
        }
        Self::parse(&bytes, store_id, id).ok_or_else(|| {
            place.unexpected(format!("{key} cannot be used by this version{}", made_by(&bytes)))
        })
    }

    fn parse(bytes: &[u8], store_id: Uuid, id: Uuid) -> Option<Self> {
        let manifest: Option<Self> = serde_json::from_slice(bytes).ok();
        manifest.filter(|manifest| {
            let names: BTreeSet<_> = manifest.files.iter().map(|file| &file.path).collect();
            manifest.version == VERSION
                && (manifest.store_id, manifest.checkpoint_id) == (store_id, id)
                && names.len() == manifest.files.len()
                && manifest.files.iter().all(File::is_known)
        })
    }
}

/// Says which version made a manifest, if it was another one. Other fields can differ then.
fn made_by(manifest: &[u8]) -> String {
    let made: Value = serde_json::from_slice(manifest).unwrap_or_default();
    let Some(version) = made
        .get("version")
        .and_then(Value::as_u64)
        .filter(|version| *version != u64::from(VERSION))
    else {
        return String::new();
    };
    let server = made
        .get("server")
        .and_then(Value::as_str)
        .map_or_else(String::new, |s| format!(" and is of server {s}"));
    format!(": it has format {version}{server}, and this one knows {VERSION}")
}

/// The store and checkpoint that a key belongs to, and whether it is the manifest.
fn parse(key: &str) -> Option<(Uuid, Uuid, bool)> {
    let mut parts = key.splitn(3, '/');
    let (store_id, id) = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
    Some((store_id, id, parts.next()? == MANIFEST))
}

/// The files that are there for one store, with their sizes.
struct There(BTreeMap<String, u64>);

impl There {
    async fn list(place: &Place, store_id: Uuid) -> Result<Self, BackupError> {
        let store = store_id.to_string();
        Ok(Self(place.sizes(&store, &store).await?))
    }

    /// The complete checkpoints, from the oldest.
    fn complete(&self) -> BTreeSet<Uuid> {
        let complete = |key: &String| parse(key).filter(|(.., complete)| *complete);
        self.0.keys().filter_map(complete).map(|(_, id, _)| id).collect()
    }

    /// Whether all files of a checkpoint are there, as long as they were.
    fn has(&self, manifest: &Manifest) -> bool {
        let folder = folder(manifest.store_id, manifest.checkpoint_id);
        let size = |file: &File| self.0.get(&format!("{folder}/{}", file.path));
        manifest.files.iter().all(|file| size(file) == Some(&file.size))
    }

    /// The manifest, if the checkpoint can be restored as far as that can be told without
    /// reading all of its files.
    async fn usable(
        &self, store: &Arc<Store>, places: &Places, id: Uuid,
    ) -> Result<Option<Manifest>, BackupError> {
        let manifest = match Manifest::read(places, store.store_id(), id).await {
            Ok(manifest) => manifest,
            Err(error @ BackupError::Unexpected { .. }) => {
                tracing::error!(%error, %id, "a checkpoint cannot be used");
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        if !self.has(&manifest) {
            tracing::error!(%id, "a checkpoint cannot be used: a file is missing or cut short");
            return Ok(None);
        }
        // If the marks were set back, there can be some of another copy of the store, which its
        // ledger does not fit.
        let (own, number) = (Arc::clone(store), manifest.head.sequence);
        if blocking(move || own.control_head_at(number)).await? != Some(manifest.head) {
            tracing::error!(%id, "a checkpoint cannot be used: it is of another copy of the store");
            return Ok(None);
        }
        Ok(Some(manifest))
    }
}

/// Every complete checkpoint of every store in this place, as store and checkpoint.
pub async fn all(place: &Place) -> Result<BTreeSet<(Uuid, Uuid)>, BackupError> {
    let keys = place.list("").await?;
    let complete = |key: &String| parse(key).filter(|(.., complete)| *complete);
    Ok(keys.iter().filter_map(complete).map(|(store_id, id, _)| (store_id, id)).collect())
}

/// When the newest complete checkpoint of this store was made.
///
/// # Errors
/// Fails if the place cannot be used.
pub async fn newest_made_at(
    store: &Arc<Store>, places: &Places,
) -> Result<Option<Timestamp>, BackupError> {
    let there = There::list(backup(places)?, store.store_id()).await?;
    for id in there.complete().into_iter().rev() {
        // One that cannot be used must not keep others from being made.
        if let Some(manifest) = there.usable(store, places, id).await? {
            return Ok(Some(manifest.made_at));
        }
    }
    Ok(None)
}

pub fn backup(places: &Places) -> Result<&Place, BackupError> {
    let none = || BackupError::NoCheckpoint("no place for checkpoints is set".to_owned());
    places.backup.as_ref().ok_or_else(none)
}

/// What a checkpoint has to wait for.
pub trait Cover: Send {
    /// Ends once this copy of the store has stored its ledger outside up to this number.
    fn cover(&mut self, sequence: u64) -> impl Future<Output = Result<(), BackupError>> + Send;
}

/// Makes a checkpoint and keeps the newest `keep`.
///
/// # Errors
/// Fails if a file does not arrive as it is here, or a place cannot be used. There is no
/// new checkpoint then. If only removing older ones fails, the result says so.
pub async fn back_up(
    store: &Arc<Store>, places: &Places, keep: usize, made_at: Timestamp, ledger: &mut impl Cover,
) -> Result<Kept, BackupError> {
    let place = backup(places)?;
    let id = Uuid::now_v7();
    // First, so that no copy is made in vain, and not without room that others can give up.
    let source = Arc::clone(store);
    let head = blocking(move || source.control_head()).await?;
    ledger.cover(head.sequence).await?;
    // The keys may not allow it, which must not end all checkpoints.
    if let Err(error) = prune(store, places, keep, id).await {
        tracing::warn!(%error, "older checkpoints could not be deleted");
    }
    let (head, staged, files) = stage(store).await?;
    let copied = async {
        let files = copy(place, &folder(store.store_id(), id), files).await;
        staged.remove().await?;
        let files = files?;
        ledger.cover(head.sequence).await?;
        complete_with(places, store.store_id(), id, made_at, head, files).await
    };
    let kept = match copied.await {
        Ok(kept) => kept,
        Err(error) => {
            // Or each try would leave a copy. If this fails too, the next one does it.
            if let Err(error) = delete(place, store.store_id(), id).await {
                tracing::warn!(%error, "an unfinished checkpoint could not be deleted");
            }
            return Err(error);
        }
    };
    // Again, since the last steps can take long too. One of a server that was replaced meanwhile
    // must neither push out those of the new one nor be taken for the newest.
    if let Err(error) = ledger.cover(head.sequence).await {
        // That it was replaced is what counts, also if the keys may not delete.
        if matches!(error, BackupError::Replaced)
            && let Err(error) = delete(place, store.store_id(), id).await
        {
            tracing::warn!(%error, "the checkpoint of a replaced server could not be deleted");
        }
        return Err(error);
    }
    let not_deleted = prune(store, places, keep, id).await.err().map(|error| error.to_string());
    Ok(Kept { not_deleted, ..kept })
}

/// Makes a checkpoint here, with the end of its ledger and its files.
async fn stage(
    store: &Arc<Store>,
) -> Result<(ControlHead, Staged, Vec<(String, PathBuf)>), BackupError> {
    let store = Arc::clone(store);
    blocking(move || {
        let checkpoint = store.checkpoint()?;
        let files = checkpoint.files()?;
        Ok((checkpoint.head, Staged(Some(checkpoint)), files))
    })
    .await
}

/// Writes the manifest, with which the checkpoint counts.
async fn complete_with(
    places: &Places, store_id: Uuid, id: Uuid, made_at: Timestamp, head: ControlHead,
    files: Vec<File>,
) -> Result<Kept, BackupError> {
    let place = backup(places)?;
    let bytes = files.iter().map(|file| file.size).sum();
    let manifest = Manifest {
        version: VERSION,
        store_id,
        checkpoint_id: id,
        made_at,
        server: env!("CARGO_PKG_VERSION").to_owned(),
        head,
        files,
    };
    // A server on a copy of the same disk may have taken this for a leftover, and deleted it.
    if !There::list(place, store_id).await?.has(&manifest) {
        return Err(place.unexpected("the files of this checkpoint are gone again"));
    }
    let manifest = serde_json::to_vec(&manifest);
    let manifest = manifest.map_err(|error| place.unexpected(error.to_string()))?;
    // First, since a checkpoint counts once its manifest is there. These are never deleted,
    // as nothing in the place of the mark is.
    let known = fingerprint(&manifest);
    let there = places.mark.create(&fingerprint_key(store_id, id), known.clone().into()).await?;
    if there.is_some_and(|there| there != known) {
        return Err(places.mark.unexpected("it has another hash for this checkpoint"));
    }
    let key = format!("{}/{MANIFEST}", folder(store_id, id));
    let there = place.create(&key, manifest.clone().into()).await?;
    if there.is_some_and(|there| there != manifest) {
        return Err(place.unexpected(format!("{key} exists already")));
    }
    Ok(Kept { id, bytes, not_deleted: None })
}

/// Copies every file, and reads each back.
async fn copy(
    place: &Place, folder: &str, files: Vec<(String, PathBuf)>,
) -> Result<Vec<File>, BackupError> {
    let mut copied = Vec::with_capacity(files.len());
    for (path, from) in files {
        let key = format!("{folder}/{path}");
        let sum = place.upload(&key, &from).await?;
        if place.download(&key, None).await? != sum {
            return Err(place.unexpected(format!("{key} did not arrive as it is here")));
        }
        copied.push(File { path, size: sum.size, sha256: sum.sha256 });
    }
    Ok(copied)
}

/// The files of a checkpoint here. Removing them can take long, so it holds up nothing else.
struct Staged(Option<Checkpoint>);

impl Staged {
    async fn remove(mut self) -> Result<(), BackupError> {
        let checkpoint = self.0.take();
        blocking(move || {
            drop(checkpoint);
            Ok(())
        })
        .await
    }
}

impl Drop for Staged {
    /// For a copy that is cut off, as when the server stops.
    fn drop(&mut self) {
        if let (Some(checkpoint), Ok(runtime)) = (self.0.take(), Handle::try_current()) {
            runtime.spawn_blocking(move || drop(checkpoint));
        }
    }
}

/// Deletes all but the newest checkpoints, and what is left of those that were not
/// completed before `newest`. One that cannot be used takes the place of no other. It goes
/// once it is older than all that are kept.
async fn prune(
    store: &Arc<Store>, places: &Places, keep: usize, newest: Uuid,
) -> Result<(), BackupError> {
    let (place, store_id) = (backup(places)?, store.store_id());
    let there = There::list(place, store_id).await?;
    let complete = there.complete();
    let mut kept = BTreeSet::new();
    for id in complete.iter().rev() {
        if there.usable(store, places, *id).await?.is_some() {
            kept.insert(*id);
        }
        if kept.len() == keep.max(1) {
            break;
        }
    }
    let oldest = kept.first().filter(|_| kept.len() == keep.max(1));
    let goes = |id: &Uuid| !complete.contains(id) || oldest.is_some_and(|oldest| id < oldest);
    // Also those of which only an interrupted copy is left, which no list has.
    let names = place.names(&store_id.to_string()).await?;
    let ids: BTreeSet<Uuid> = names.iter().filter_map(|name| name.parse().ok()).collect();
    let mut done = Ok(());
    for id in ids.iter().filter(|id| **id < newest && goes(id)) {
        let gone = async {
            // A server on a copy of the same disk can have completed it since the list was made.
            let manifest = format!("{}/{MANIFEST}", folder(store_id, *id));
            if !complete.contains(id) && place.has(&manifest).await? {
                return Ok(());
            }
            delete(place, store_id, *id).await
        };
        // One that stays must not keep the others, which can have what was erased.
        if let Err(error) = gone.await {
            done = Err(error);
        }
    }
    done
}

async fn delete(place: &Place, store_id: Uuid, id: Uuid) -> Result<(), BackupError> {
    let folder = folder(store_id, id);
    // First, so that no checkpoint is offered that has lost some of its files.
    place.delete(&format!("{folder}/{MANIFEST}")).await?;
    place.delete_all(&folder).await
}

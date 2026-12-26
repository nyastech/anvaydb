//! Makes a store from a checkpoint, with every change of access and every erasure since.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anvay_core::Timestamp;
use anvay_storage::{ControlHead, Isolation, Options, Store, StoreError};
use tokio::runtime::Handle;
use uuid::Uuid;

use crate::checkpoints::{Manifest, all, backup, folder};
use crate::ledger::{Mark, Part};
use crate::place::Place;
use crate::{BackupError, Places, blocking};

/// What to restore.
#[derive(Debug, Default, Clone, Copy)]
pub struct Wanted {
    /// The newest, if it is not given.
    pub checkpoint: Option<Uuid>,
    /// Needed only if the place has checkpoints of several stores.
    pub store_id: Option<Uuid>,
    /// Also applies changes at the end of the ledger that have no mark. Whoever can write to
    /// the ledger could have added them.
    pub accept_unmarked: bool,
}

/// What was restored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Restored {
    pub store_id: Uuid,
    pub checkpoint: Uuid,
    pub made_at: Timestamp,
    /// Changes of access and erasures since the checkpoint.
    pub changes: u64,
}

fn isolated(why: impl Into<String>) -> BackupError {
    BackupError::Isolated(why.into())
}

/// Restores to an empty folder, or goes on where an earlier try stopped. No other store
/// is changed.
///
/// # Errors
/// Fails if a file is not as it was, or the ledger does not lead to the mark exactly. No
/// server opens the folder then.
pub async fn restore(
    places: &Places, data_dir: &Path, wanted: Wanted,
) -> Result<Restored, BackupError> {
    let place = backup(places)?;
    let manifest = choose(place, data_dir, wanted).await?;
    let isolation = Isolation::begin(data_dir, manifest.checkpoint_id)?;
    let isolation = copy(places, isolation, &manifest)?;
    let path = data_dir.to_owned();
    let options = Options { isolated: true, ..Options::default() };
    let store = Arc::new(blocking(move || Store::open(&path, options)).await?);
    if store.store_id() != manifest.store_id {
        return Err(isolated("the files are of another store"));
    }
    apply(places, &store, wanted.accept_unmarked).await?;
    let changes = store.control_head()?.sequence.saturating_sub(manifest.head.sequence);
    blocking(move || {
        // Closed first, so that a server can open it at once.
        drop(store);
        isolation.end()
    })
    .await?;
    let Manifest { store_id, checkpoint_id: checkpoint, made_at, .. } = manifest;
    Ok(Restored { store_id, checkpoint, made_at, changes })
}

/// The checkpoint that is in the folder already, or the one that is wanted.
async fn choose(place: &Place, path: &Path, wanted: Wanted) -> Result<Manifest, BackupError> {
    let wanted_id = match (wanted.checkpoint, Isolation::copied(path)?) {
        (None, copied) => copied,
        (wanted, _) => wanted,
    };
    let found = all(place).await?;
    let mut fitting = found.iter().filter(|(store_id, id)| {
        wanted.store_id.is_none_or(|wanted| wanted == *store_id)
            && wanted_id.is_none_or(|wanted| wanted == *id)
    });
    let Some(first) = fitting.next() else {
        let ids: Vec<_> = found.iter().map(|(_, id)| id.to_string()).collect();
        let there = format!("no such checkpoint; there are: {}", ids.join(", "));
        return Err(BackupError::NoCheckpoint(there));
    };
    let (store_id, id) = fitting.next_back().unwrap_or(first);
    if *store_id != first.0 {
        let several = "there are checkpoints of several stores; name one of them";
        return Err(BackupError::NoCheckpoint(several.to_owned()));
    }
    Manifest::read(place, *store_id, *id).await
}

/// Copies every file of the checkpoint, and checks each.
fn copy(
    places: &Places, mut isolation: Isolation, manifest: &Manifest,
) -> Result<Isolation, BackupError> {
    let place = backup(places)?;
    let from = folder(manifest.store_id, manifest.checkpoint_id);
    let copying = async |to: PathBuf| {
        for file in &manifest.files {
            let key = format!("{from}/{}", file.path);
            let sum = place.download(&key, Some(&to.join(&file.path))).await?;
            if !file.is(&sum) {
                return Err(place.unexpected(format!("{key} is not as it was")));
            }
        }
        Ok(())
    };
    // The folder is locked meanwhile, and only a plain call can hold the lock.
    tokio::task::block_in_place(|| {
        isolation.copy_once(|to| Handle::current().block_on(copying(to.to_owned())))
    })?;
    Ok(isolation)
}

/// Applies the ledger up to the mark, and makes the next mark.
async fn apply(
    places: &Places, store: &Arc<Store>, accept_unmarked: bool,
) -> Result<(), BackupError> {
    let store_id = store.store_id();
    let mark = Mark::newest(&places.mark, store_id).await?;
    let mark = mark.ok_or_else(|| isolated("there is no mark for this store"))?;
    let parts = Part::all(&places.ledger, store_id).await?;
    let own = store.control_head()?;
    let mut way = marked(&places.ledger, &parts, own, mark.head).await?;
    let (unmarked, end) = unmarked(&places.ledger, &parts, &mark).await?;
    if !unmarked.is_empty() && !accept_unmarked {
        let changes = end.sequence - mark.head.sequence;
        return Err(isolated(format!(
            "the ledger has {changes} changes after its mark, which nothing confirms"
        )));
    }
    way.extend(unmarked);
    for part in way {
        apply_part(&places.ledger, store, &part).await?;
    }
    if store.control_head()? != end {
        return Err(isolated("the ledger does not lead to the mark"));
    }
    let new = Arc::clone(store);
    let writer = blocking(move || new.replace_control_writer()).await?;
    match mark.next(writer, end).create(&places.mark).await {
        Err(BackupError::Replaced) => {
            Err(isolated("another server made a mark meanwhile; stop it and run this again"))
        }
        made => made,
    }?;
    let noted = Arc::clone(store);
    blocking(move || noted.note_stored(end.sequence)).await
}

/// Applies the entries that the store does not have yet.
async fn apply_part(ledger: &Place, store: &Arc<Store>, part: &Part) -> Result<(), BackupError> {
    let entries = part.read(ledger).await?;
    let mut entries = entries.ok_or_else(|| isolated("the ledger has changed meanwhile"))?;
    let store = Arc::clone(store);
    let applied = blocking(move || {
        let own = store.control_head()?.sequence;
        entries.retain(|entry| entry.sequence > own);
        store.apply_control(&entries)
    });
    applied.await.map_err(|error| match error {
        BackupError::Store(StoreError::Inconsistent(why)) => isolated(why),
        error => error,
    })
}

/// The parts that lead from a place in the ledger to the mark, found from the end, where only
/// one hash fits.
async fn marked(
    ledger: &Place, parts: &[Part], own: ControlHead, mark: ControlHead,
) -> Result<Vec<Part>, BackupError> {
    if mark.sequence < own.sequence {
        return Err(isolated("the mark is older than the checkpoint"));
    }
    let (mut way, mut at) = (Vec::new(), mark);
    while at.sequence > own.sequence {
        let mut before = None;
        for part in parts.iter().filter(|part| part.ends_at(at)) {
            let entries = part.read(ledger).await?;
            if let Some(first) = entries.as_ref().and_then(|entries| entries.first()) {
                before = Some((part, first.before()?));
                break;
            }
        }
        let Some((part, earlier)) = before else {
            let missing = format!("the ledger has no intact entries up to number {}", at.sequence);
            return Err(isolated(missing));
        };
        way.push(part.clone());
        at = earlier;
    }
    if at.sequence == own.sequence && at != own {
        return Err(isolated("the ledger is not the one of this checkpoint"));
    }
    way.reverse();
    Ok(way)
}

/// The parts after the mark, from the server that made it. Those of others were refused.
async fn unmarked(
    ledger: &Place, parts: &[Part], mark: &Mark,
) -> Result<(Vec<Part>, ControlHead), BackupError> {
    let own = |part: &&Part| part.writer == mark.writer && part.last > mark.head.sequence;
    let last = parts.iter().filter(own).map(|part| part.last).max();
    let (mut way, mut at) = (Vec::new(), mark.head);
    while last.is_some_and(|last| last > at.sequence) {
        // A server that was stopped between the two may have stored more the next time.
        let next = parts.iter().filter(own).filter(|part| part.first == at.sequence + 1);
        let next = next.max_by_key(|part| part.last);
        let entries = match next {
            Some(part) => part.read(ledger).await?,
            None => None,
        };
        let entries = entries.filter(|e| e.first().is_some_and(|first| first.follows(at)));
        let (Some(part), Some(entry)) = (next, entries.as_ref().and_then(|e| e.last())) else {
            return Err(isolated("the ledger has entries after its mark that do not follow it"));
        };
        way.push(part.clone());
        at = entry.head();
    }
    Ok((way, at))
}

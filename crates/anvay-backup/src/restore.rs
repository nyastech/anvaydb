//! Makes a store from a checkpoint, with every change of access and every erasure since.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use anvay_core::Timestamp;
use anvay_storage::{ControlEntry, ControlHead, Isolation, Options, Store, StoreError};
use futures_util::{StreamExt, TryStreamExt, stream};
use uuid::Uuid;

use crate::checkpoints::{Manifest, all, backup, folder};
use crate::ledger::{Mark, Part};
use crate::place::Place;
use crate::{BackupError, Places, blocking};

const MARKS_AT_ONCE: usize = 64;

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
    let manifest = choose(places, data_dir, wanted).await?;
    let isolation = copy(places, data_dir, &manifest).await?;
    let path = data_dir.to_owned();
    let options = Options { isolated: true, ..Options::default() };
    let store = Arc::new(blocking(move || Store::open(&path, options)).await?);
    if store.store_id() != manifest.store_id {
        return Err(isolated("the files are of another store"));
    }
    apply(places, &store, manifest.head, wanted.accept_unmarked).await?;
    let changes = blocking(move || {
        let end = store.control_head()?.sequence;
        let in_use = StoreError::Inconsistent("the restored store is still in use");
        isolation.end(Arc::into_inner(store).ok_or(in_use)?)?;
        Ok(end.saturating_sub(manifest.head.sequence))
    })
    .await?;
    let Manifest { store_id, checkpoint_id: checkpoint, made_at, .. } = manifest;
    Ok(Restored { store_id, checkpoint, made_at, changes })
}

/// The checkpoint that is in the folder already, or the one that is wanted.
async fn choose(places: &Places, path: &Path, wanted: Wanted) -> Result<Manifest, BackupError> {
    let wanted_id = wanted.checkpoint;
    let folder = path.to_owned();
    if let Some((id, details)) = blocking(move || Isolation::copied(&folder)).await?
        && wanted_id.is_none_or(|wanted| wanted == id)
    {
        let manifest = Manifest::from_details(&details)?;
        if wanted.store_id.is_some_and(|wanted| wanted != manifest.store_id) {
            let other = "the folder already has a checkpoint of another store";
            return Err(BackupError::NoCheckpoint(other.to_owned()));
        }
        return Ok(manifest);
    }
    let found = all(backup(places)?).await?;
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
    Manifest::read(places, *store_id, *id).await
}

/// Copies every file of the checkpoint, and checks each.
async fn copy(
    places: &Places, data_dir: &Path, manifest: &Manifest,
) -> Result<Isolation, BackupError> {
    let (path, id, details) = (data_dir.to_owned(), manifest.checkpoint_id, manifest.to_details()?);
    let (mut isolation, needs_files) = blocking(move || {
        let isolation = Isolation::begin(&path, id, details)?;
        let needs_files = isolation.needs_files()?;
        Ok((isolation, needs_files))
    })
    .await?;
    if needs_files {
        let place = backup(places)?;
        let from = folder(manifest.store_id, id);
        for file in &manifest.files {
            let key = format!("{from}/{}", file.path);
            let sum = place.download(&key, Some(&data_dir.join(&file.path))).await?;
            if !file.is(&sum) {
                return Err(place.unexpected(format!("{key} is not as it was")));
            }
        }
    }
    blocking(move || {
        isolation.has_files()?;
        Ok(isolation)
    })
    .await
}

/// Applies the ledger up to the mark, and makes the next mark.
async fn apply(
    places: &Places, store: &Arc<Store>, checkpoint: ControlHead, accept_unmarked: bool,
) -> Result<(), BackupError> {
    let store_id = store.store_id();
    let mark = Mark::newest(&places.mark, store_id).await?;
    let mark = mark.ok_or_else(|| isolated("there is no mark for this store"))?;
    let parts = Part::all(&places.ledger, store_id).await?;
    let (reader, marked_at) = (Arc::clone(store), mark.head.sequence);
    let heads = move || Ok((reader.control_head()?, reader.control_head_at(marked_at)?));
    let (own, own_at_mark) = blocking(heads).await?;
    // An earlier try was told to accept entries without a mark, and stopped before it made one.
    let accepted = own.sequence > mark.head.sequence
        && checkpoint.sequence <= mark.head.sequence
        && own_at_mark == Some(mark.head);
    let way =
        if accepted { Vec::new() } else { marked(&places.ledger, &parts, own, mark.head).await? };
    let after = after_mark(places, &mark, &parts).await?;
    let last = after.iter().map(|part| part.last).chain([own.sequence]).max();
    let changes = last.unwrap_or(0).saturating_sub(mark.head.sequence);
    if changes > 0 && !accept_unmarked {
        return Err(isolated(format!(
            "the ledger has {changes} changes after its mark, which nothing confirms"
        )));
    }
    let (unmarked, end) = unmarked(&places.ledger, &after, mark.head).await?;
    let over = after.iter().filter(|part| part.last > end.sequence).count();
    if over > 0 {
        tracing::warn!(parts = over, "left out parts of the ledger that do not follow its mark");
    }
    for part in way {
        let entries = part.read(&places.ledger).await?;
        let entries = entries.ok_or_else(|| isolated("the ledger has changed meanwhile"))?;
        apply_new(store, entries).await?;
    }
    apply_new(store, unmarked).await?;
    let reader = Arc::clone(store);
    if blocking(move || reader.control_head()).await? != end {
        return Err(isolated("the ledger does not lead to the mark"));
    }
    take_over(places, store, &mark, end).await
}

/// Makes the next mark as another copy of the store than all before.
async fn take_over(
    places: &Places, store: &Arc<Store>, mark: &Mark, end: ControlHead,
) -> Result<(), BackupError> {
    let new = Arc::clone(store);
    let writer = blocking(move || new.replace_control_writer()).await?;
    if mark.next(writer, end).create(&places.mark).await?.is_some() {
        return Err(isolated("another server made a mark meanwhile; stop it and run this again"));
    }
    let noted = Arc::clone(store);
    blocking(move || noted.note_stored(end.sequence)).await
}

/// The parts with something after this mark that count. A copy of the store that has made an
/// earlier mark was replaced, and what it still added does not. If one has made no mark up
/// to this, then this is not the newest that there was.
async fn after_mark<'a>(
    places: &Places, mark: &Mark, parts: &'a [Part],
) -> Result<Vec<&'a Part>, BackupError> {
    let after = parts.iter().filter(|part| part.last > mark.head.sequence);
    let mut unknown: BTreeSet<_> = after.clone().map(|part| part.writer).collect();
    unknown.remove(&mark.writer);
    // From the newest, since it is most likely there. Several at once, since a server that no
    // mark knows makes this read all that there ever were.
    let earlier = (1..mark.number).rev();
    let read = |number| Mark::read(&places.mark, mark.store_id, number);
    let mut earlier = stream::iter(earlier).map(read).buffer_unordered(MARKS_AT_ONCE);
    while !unknown.is_empty()
        && let Some(earlier) = earlier.try_next().await?
    {
        if let Some(earlier) = earlier {
            unknown.remove(&earlier.writer);
        }
    }
    let counts = |part: &&Part| part.writer == mark.writer || unknown.contains(&part.writer);
    Ok(after.filter(counts).collect())
}

/// Applies the entries that the store does not have yet.
async fn apply_new(store: &Arc<Store>, mut entries: Vec<ControlEntry>) -> Result<(), BackupError> {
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
    let mut ends: BTreeMap<_, Vec<&Part>> = BTreeMap::new();
    for part in parts {
        ends.entry(part.end()).or_default().push(part);
    }
    let (mut way, mut at) = (Vec::new(), mark);
    while at.sequence > own.sequence {
        let mut before = None;
        let hash = at.hash.to_string();
        for part in ends.get(&(at.sequence, hash.as_str())).into_iter().flatten() {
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
        way.push(Part::clone(part));
        at = earlier;
    }
    if at.sequence == own.sequence && at != own {
        return Err(isolated("the ledger is not the one of this checkpoint"));
    }
    way.reverse();
    Ok(way)
}

/// The entries after the mark that follow it. Others can be left from a server that ran on
/// a copy of the same disk, whose own mark was refused. A part can begin before the mark,
/// if the server that made it did not know of this mark.
async fn unmarked(
    ledger: &Place, parts: &[&Part], mark: ControlHead,
) -> Result<(Vec<ControlEntry>, ControlHead), BackupError> {
    let mut known: BTreeMap<u64, Vec<ControlEntry>> = BTreeMap::new();
    let mut damaged = Vec::new();
    for part in parts {
        let Some(entries) = part.read(ledger).await? else {
            damaged.push(part);
            continue;
        };
        for entry in entries {
            let same = known.entry(entry.sequence).or_default();
            if entry.sequence > mark.sequence && !same.contains(&entry) {
                same.push(entry);
            }
        }
    }
    // Whether each can be followed back to the number of the mark, and so either follows it or
    // is seen to be of another history.
    let is_linked = |entry: &ControlEntry| {
        let Some(number) = entry.sequence.checked_sub(1) else { return false };
        let before = known.get(&number).into_iter().flatten();
        number == mark.sequence || before.into_iter().any(|before| entry.follows(before.head()))
    };
    let linked = known.values().flatten().all(is_linked);
    let (mut way, mut at) = (Vec::new(), mark);
    while let Some(next) = known.remove(&(at.sequence + 1)) {
        let mut next = next.into_iter().filter(|entry| entry.follows(at));
        let Some(entry) = next.next() else { break };
        if next.next().is_some() {
            return Err(isolated("the ledger goes on in two ways after its mark"));
        }
        at = entry.head();
        way.push(entry);
    }
    // The hash in its name can tell that all in it is known from others. If not, it can have
    // anything, such as a withdrawal of access.
    let is_known = |part: &Part| way.iter().any(|entry| part.ends_at(entry.head()));
    if !damaged.iter().all(|part| is_known(part)) {
        return Err(isolated("the ledger has a damaged part after its mark"));
    }
    if !linked {
        return Err(isolated("the ledger has a gap after its mark"));
    }
    Ok((way, at))
}

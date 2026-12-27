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
    /// the ledger could have added them. And leaves out those that the error names as others,
    /// which are lost then.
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

/// Applies the ledger, and makes the next mark.
async fn apply(
    places: &Places, store: &Arc<Store>, checkpoint: ControlHead, accept_unmarked: bool,
) -> Result<(), BackupError> {
    let store_id = store.store_id();
    let mark = Mark::newest(&places.mark, store_id).await?;
    let mark = mark.ok_or_else(|| isolated("there is no mark for this store"))?;
    let parts = Part::all(&places.ledger, store_id).await?;
    let own = lead_to_mark(places, store, checkpoint, &mark, &parts).await?;
    let others = divergent(places, store, &mark, &parts).await?;
    let after = after_mark(places, &mark, &parts).await?;
    let last = after.iter().map(|part| part.last).chain([own.sequence]).max();
    let changes = last.unwrap_or(0).saturating_sub(mark.head.sequence);
    if !accept_unmarked {
        // Both at once, since this is what somebody goes by who then accepts it.
        let ahead = (changes > 0).then(|| {
            format!("the ledger has {changes} changes after its mark, which nothing confirms")
        });
        let beside = (!others.is_empty()).then(|| format!("the ledger has {}", others.join(", ")));
        let why: Vec<_> = ahead.into_iter().chain(beside).collect();
        if !why.is_empty() {
            return Err(isolated(why.join("; ")));
        }
    }
    let (unmarked, end) = unmarked(&places.ledger, &after, mark.head).await?;
    let over = after.iter().filter(|part| part.last > end.sequence);
    let over = over.map(|part| format!("changes that do not follow the mark: {}", part.key()));
    for part in others.into_iter().chain(over) {
        tracing::warn!("left out {part}");
    }
    apply_new(store, unmarked).await?;
    let reader = Arc::clone(store);
    if blocking(move || reader.control_head()).await? != end {
        return Err(isolated("the ledger does not lead to the mark"));
    }
    take_over(places, store, &mark, end).await
}

/// Applies the ledger up to the mark. Returns where the store is then.
async fn lead_to_mark(
    places: &Places, store: &Arc<Store>, checkpoint: ControlHead, mark: &Mark, parts: &[Part],
) -> Result<ControlHead, BackupError> {
    let (reader, marked_at) = (Arc::clone(store), mark.head.sequence);
    let heads = move || Ok((reader.control_head()?, reader.control_head_at(marked_at)?));
    let (own, own_at_mark) = blocking(heads).await?;
    // An earlier try was told to accept entries without a mark, and stopped before it made one.
    let accepted = own.sequence > mark.head.sequence
        && checkpoint.sequence <= mark.head.sequence
        && own_at_mark == Some(mark.head);
    if accepted {
        return Ok(own);
    }
    for part in marked(&places.ledger, parts, own, mark.head).await? {
        let entries = part.read(&places.ledger).await?;
        let entries = entries.ok_or_else(|| isolated("the ledger has changed meanwhile"))?;
        apply_new(store, entries).await?;
    }
    let reader = Arc::clone(store);
    let own = blocking(move || reader.control_head()).await?;
    if own != mark.head {
        return Err(isolated("the ledger does not lead to the mark"));
    }
    Ok(own)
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
    let writers = after.clone().map(|part| part.writer).collect();
    let unknown = without_mark(places, mark, writers).await?;
    let counts = |part: &&Part| part.writer == mark.writer || unknown.contains(&part.writer);
    let (after, replaced): (Vec<_>, Vec<_>) = after.partition(counts);
    for part in replaced {
        tracing::warn!("left out changes of a server that had been replaced: {}", part.key());
    }
    Ok(after)
}

/// Those of these copies of the store that have made no mark up to this.
async fn without_mark(
    places: &Places, mark: &Mark, mut unknown: BTreeSet<Uuid>,
) -> Result<BTreeSet<Uuid>, BackupError> {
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
    Ok(unknown)
}

/// What other servers have stored beside what led to the mark, if no restore has dealt with
/// that yet. One of them can have been the right one: the marks were set back, and then the
/// server from before it, or a copy of its disk, went on. What the right one withdrew or
/// erased would be back without a word. Two copies can also have stored at the same moment.
async fn divergent(
    places: &Places, store: &Arc<Store>, mark: &Mark, parts: &[Part],
) -> Result<Vec<String>, BackupError> {
    // Also those from before the checkpoint, which can itself be of the server that went on.
    let up_to_mark = |part: &&Part| part.last <= mark.head.sequence;
    let mut others: Vec<_> = parts.iter().filter(up_to_mark).cloned().collect();
    let store = Arc::clone(store);
    let others = blocking(move || {
        let mut at = BTreeMap::new();
        for part in &others {
            at.insert(part.last, store.control_head_at(part.last)?);
        }
        let is_own = |part: &Part| at.get(&part.last).copied().flatten();
        others.retain(|part| is_own(part).is_none_or(|head| !part.ends_at(head)));
        Ok(others)
    })
    .await?;
    let writers = others.iter().map(|part| part.writer).collect();
    let unknown = without_mark(places, mark, writers).await?;
    // Those that earlier marks know were replaced by a restore, so what they had not stored by
    // then does not count. Two copies of a disk have no restore between them, and one writer.
    let describe = |part: &Part| {
        let key = part.key();
        if part.writer == mark.writer {
            Some(format!("other changes of another copy of the same disk: {key}"))
        } else if unknown.contains(&part.writer) {
            Some(format!("other changes of a server that no mark knows: {key}"))
        } else {
            tracing::warn!("left out changes of a server that had been replaced: {key}");
            None
        }
    };
    Ok(others.iter().filter_map(describe).collect())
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
    // They are in order, and the last of a list is tried first. That is to be the longest.
    for part in parts.iter().rev() {
        ends.entry(part.end()).or_default().push(part);
    }
    let ending = |at: ControlHead| {
        let hash = at.hash.to_string();
        ends.get(&(at.sequence, hash.as_str())).cloned().unwrap_or_default()
    };
    // Parts can overlap, so one that fits can lead to where another is missing. Then the next
    // one is tried. Each place is left only once, however it was reached.
    let mut after = BTreeMap::new();
    let (mut at, mut lowest) = (mark, mark.sequence);
    let mut open = ending(mark);
    while at.sequence > own.sequence {
        let Some(part) = open.pop() else {
            let missing = format!("the ledger has no intact entries up to number {lowest}");
            return Err(isolated(missing));
        };
        if after.contains_key(&part.first.saturating_sub(1)) {
            continue;
        }
        let entries = part.read(ledger).await?;
        let Some(first) = entries.as_ref().and_then(|entries| entries.first()) else { continue };
        at = first.before()?;
        lowest = lowest.min(at.sequence);
        after.insert(at.sequence, part);
        open.extend(ending(at));
    }
    if at.sequence == own.sequence && at != own {
        return Err(isolated("the ledger is not the one of this checkpoint"));
    }
    let (mut way, mut from) = (Vec::new(), at.sequence);
    while let Some(part) = after.get(&from).filter(|_| from < mark.sequence) {
        way.push(Part::clone(part));
        from = part.last;
    }
    Ok(way)
}

/// All different entries after the mark by number, and the parts that cannot be read.
async fn read_after<'a>(
    ledger: &Place, parts: &[&'a Part], mark: ControlHead,
) -> Result<(BTreeMap<u64, Vec<ControlEntry>>, Vec<&'a Part>), BackupError> {
    let mut known: BTreeMap<u64, Vec<ControlEntry>> = BTreeMap::new();
    let mut damaged = Vec::new();
    for part in parts {
        let Some(entries) = part.read(ledger).await? else {
            damaged.push(*part);
            continue;
        };
        for entry in entries {
            let same = known.entry(entry.sequence).or_default();
            if entry.sequence > mark.sequence && !same.contains(&entry) {
                same.push(entry);
            }
        }
    }
    Ok((known, damaged))
}

/// The entries after the mark that follow it. Others can be left from a server that ran on
/// a copy of the same disk, whose own mark was refused. A part can begin before the mark,
/// if the server that made it did not know of this mark.
async fn unmarked(
    ledger: &Place, parts: &[&Part], mark: ControlHead,
) -> Result<(Vec<ControlEntry>, ControlHead), BackupError> {
    let (mut known, damaged) = read_after(ledger, parts, mark).await?;
    // Whether each can be followed back to the number of the mark, and so either follows it or
    // is seen to be of another history.
    let is_linked = |entry: &ControlEntry| {
        let Some(number) = entry.sequence.checked_sub(1) else { return false };
        let before = known.get(&number).into_iter().flatten();
        number == mark.sequence || before.into_iter().any(|before| entry.follows(before.head()))
    };
    let gap = known.values().flatten().find(|entry| !is_linked(entry)).map(|entry| entry.sequence);
    let (mut way, mut at) = (Vec::new(), mark);
    while let Some(next) = known.remove(&(at.sequence + 1)) {
        let mut next = next.into_iter().filter(|entry| entry.follows(at));
        let Some(entry) = next.next() else { break };
        if next.next().is_some() {
            let number = entry.sequence;
            let why = format!("the ledger goes on in two ways after its mark, at number {number}");
            return Err(isolated(why));
        }
        at = entry.head();
        way.push(entry);
    }
    // The hash in its name can tell that all in it is known from others. If not, it can have
    // anything, such as a withdrawal of access.
    let is_known = |part: &Part| way.iter().any(|entry| part.ends_at(entry.head()));
    if let Some(part) = damaged.iter().find(|part| !is_known(part)) {
        let why = format!("the ledger has a damaged part after its mark: {}", part.key());
        return Err(isolated(why));
    }
    if let Some(number) = gap {
        let why = format!("the ledger has a gap after its mark, before number {number}");
        return Err(isolated(why));
    }
    // No server stores a part of a write, but whoever can write there could have cut one short.
    if way.last().is_some_and(|last| last.has_more().unwrap_or(true)) {
        let why = format!("the ledger ends in the middle of a write, at number {}", at.sequence);
        return Err(isolated(why));
    }
    Ok((way, at))
}

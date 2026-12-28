//! V05a: follows changes, rebuilds, compares both and measures searches.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use anvay_core::ScopePath;
use anvay_index::{Progress, TextIndex};
use anvay_storage::{Options, Store};
use serde::Serialize;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::time::Instant;

use crate::data::{self, Random, WORKSPACES};
use crate::{Result, SEED, Times, copy_to_disk, largest};

const PROFILES: [usize; 2] = [10_000, 100_000];
const QUERIES: usize = 2_000;
/// What a recall with the default limit asks the index for.
const LIMIT: usize = 30;

#[derive(Serialize)]
pub struct Measurement {
    run: usize,
    events: usize,
    replaced: usize,
    removed: usize,
    indexed: usize,
    /// Events that differ between the index that followed and the rebuilt one.
    mismatches: usize,
    rebuild_seconds: f64,
    index_bytes_per_event: u64,
    /// The first searches after opening the index, and the same ones again.
    queries: usize,
    first: Times,
    warm: Times,
}

fn catch_up(index: &TextIndex) -> Result<()> {
    while index.step()? != Progress::Idle {}
    Ok(())
}

/// Captures `events`, and changes some of them, while an index follows.
fn fill(dir: &Path, events: usize, seed: u64) -> Result<(Arc<Store>, TextIndex, [usize; 2])> {
    let (store, callers) = data::store(dir)?;
    let store = Arc::new(store);
    let index = TextIndex::open(Arc::clone(&store), dir);
    let done = AtomicBool::new(false);
    let changed = thread::scope(|threads| -> Result<[usize; 2]> {
        let following = threads.spawn(|| -> Result<()> {
            while !done.load(Ordering::Acquire) {
                index.step()?;
            }
            catch_up(&index)
        });
        let result = change(&store, &callers, events, seed);
        done.store(true, Ordering::Release);
        following.join().map_err(|_| "the indexing thread panicked")??;
        result
    })?;
    Ok((store, index, changed))
}

fn change(
    store: &Store, callers: &[anvay_storage::Identity], events: usize, seed: u64,
) -> Result<[usize; 2]> {
    let mut random = Random::new(seed);
    let mut present = Vec::new();
    let [mut replaced, mut removed] = [0; 2];
    for n in 0..events {
        present.push(data::capture(store, callers, &mut random, n)?);
        let choice = random.below(100);
        let position = random.below(present.len());
        if choice < 5 {
            let (workspace, id) = *present.get(position).ok_or("no event")?;
            let content = data::content(&mut random, workspace);
            store.replace_event(data::caller(callers, workspace)?.tenant(), id, content)?;
            replaced += 1;
        } else if choice < 8 {
            let (workspace, id) = present.swap_remove(position);
            store.remove_event(data::caller(callers, workspace)?.tenant(), id)?;
            removed += 1;
        }
    }
    Ok([replaced, removed])
}

fn searches(index: &TextIndex, store: &Store, seed: u64, count: usize) -> Result<Times> {
    let mut random = Random::new(seed ^ 1);
    let mut times = Vec::with_capacity(count);
    let now = anvay_core::Timestamp::from_micros(0);
    let mut found = 0;
    for _ in 0..count {
        let workspace = random.skewed(WORKSPACES);
        let caller = store.authenticate(&data::token(data::tenant(workspace)), now)?;
        let words = 1 + random.below(8);
        let query = data::words(&mut random, words);
        let scope = ScopePath::parse(&data::scope(workspace))?;
        let started = Instant::now();
        found += index.search(caller.tenant(), &scope, &query, LIMIT)?.len();
        times.push(started.elapsed());
    }
    if found < count {
        return Err("the searches found almost nothing".into());
    }
    Ok(Times::of(times))
}

/// All files of a folder and those in it.
pub fn folder_bytes(dir: &Path) -> Result<u64> {
    let mut total = 0;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.metadata()?;
        total += if kind.is_dir() { folder_bytes(&entry.path())? } else { kind.len() };
    }
    Ok(total)
}

/// Also returns the folder of the store, with the index that followed.
pub fn measure(
    fill_dir: &Path, work_dir: &Path, run: usize, events: usize, queries: usize,
) -> Result<(Measurement, TempDir)> {
    let seed = SEED + run as u64;
    let filled = tempfile::tempdir_in(fill_dir)?;
    let (store, following, [replaced, removed]) = fill(filled.path(), events, seed)?;
    let followed = following.entries().ok_or("the followed index is gone")?;
    drop((following, store));
    let dir = copy_to_disk(filled.path(), work_dir)?;
    drop(filled);
    let store = Arc::new(Store::open(dir.path(), Options::default())?);

    let fresh = tempfile::tempdir_in(work_dir)?;
    let started = Instant::now();
    let index = TextIndex::open(Arc::clone(&store), fresh.path());
    if index.step()? != Progress::Rebuilt {
        return Err("the index was not rebuilt".into());
    }
    let rebuild_seconds = started.elapsed().as_secs_f64();
    let rebuilt = index.entries().ok_or("the rebuilt index is gone")?;
    // Both are sorted, so an entry that only one of them has is a mismatch.
    let common = followed.iter().filter(|entry| rebuilt.binary_search(entry).is_ok()).count();
    drop(index);

    let index = TextIndex::open(Arc::clone(&store), dir.path());
    let first = searches(&index, &store, seed, queries)?;
    let warm = searches(&index, &store, seed, queries)?;
    let bytes = folder_bytes(&dir.path().join("index"))?;
    let measured = Measurement {
        run,
        events,
        replaced,
        removed,
        indexed: rebuilt.len(),
        mismatches: followed.len() + rebuilt.len() - 2 * common,
        rebuild_seconds,
        index_bytes_per_event: bytes / rebuilt.len().max(1) as u64,
        queries,
        first,
        warm,
    };
    drop((index, store));
    Ok((measured, dir))
}

pub fn run(
    fill_dir: &Path, work_dir: &Path, full: bool, results: &mut Vec<Measurement>,
) -> Result<()> {
    let runs = if full { 5 } else { 1 };
    for run in 0..runs {
        for events in PROFILES {
            let (events, queries) =
                if full { (events, QUERIES) } else { (events / 50, QUERIES / 10) };
            results.push(measure(fill_dir, work_dir, run, events, queries)?.0);
        }
    }
    Ok(())
}

pub fn metrics(results: &[Measurement]) -> Value {
    let size = results.iter().map(|run| run.events).max().unwrap_or(0);
    let large: Vec<&Measurement> = results.iter().filter(|run| run.events == size).collect();
    json!({
        "index_runs": large.len(),
        "largest_profile_events": size,
        "rebuild_mismatches": results.iter().map(|run| run.mismatches).sum::<usize>(),
        "rebuild_seconds": largest(large.iter().map(|run| run.rebuild_seconds)),
        "query_p95_ms": largest(large.iter().map(|run| run.first.p95.max(run.warm.p95))),
    })
}

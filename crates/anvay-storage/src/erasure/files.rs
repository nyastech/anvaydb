//! Rewrites the files that still have purged data in them.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::PoisonError;
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anvay_core::{ScopePath, Timestamp};
use rocksdb::properties::{BACKGROUND_ERRORS, OLDEST_SNAPSHOT_TIME};
use rocksdb::{BottommostLevelCompaction, CompactOptions, FlushOptions, WriteBatch};
use uuid::Uuid;

use super::{Erasure, ErasureState, Unfinished, erasure_key, unfinished_key};
use crate::capture::event_key;
use crate::format::sync;
use crate::keys::{
    BELIEFS, CONTROL, ERASURES, EVENTS, FAMILIES, KNOWLEDGE, Key, Kind, META, VECTORS,
};
use crate::vectors::end_of;
use crate::{Store, StoreError, wal};

/// How long to wait for reads that began before, and for the old logs to go.
const PATIENCE: Duration = Duration::from_secs(60);
/// How long deleting a file takes, once it is under way.
const SOON: Duration = Duration::from_secs(1);
const PAUSE: Duration = Duration::from_millis(20);

/// Waits until `done`, or returns `false` once the time is up.
fn wait_until(
    patience: Duration, mut done: impl FnMut() -> Result<bool, StoreError>,
) -> Result<bool, StoreError> {
    let end = Instant::now() + patience;
    while !done()? {
        if Instant::now() > end {
            return Ok(false);
        }
        sleep(PAUSE);
    }
    Ok(true)
}

/// The numbers of all files that are still there and have such a name.
fn numbers(database: &Path, before: &str, after: &str) -> Result<BTreeSet<u64>, StoreError> {
    let mut numbers = BTreeSet::new();
    for entry in fs::read_dir(database)? {
        let name = entry?.file_name();
        let digits = name.to_str().and_then(|name| name.strip_prefix(before)?.strip_suffix(after));
        numbers.extend(digits.and_then(|digits| digits.parse::<u64>().ok()));
    }
    Ok(numbers)
}

fn manifests(database: &Path) -> Result<BTreeSet<u64>, StoreError> {
    numbers(database, "MANIFEST-", "")
}

/// The numbers of files that were still there after others had taken their place.
#[derive(Debug)]
pub struct Replaced(BTreeSet<u64>);

/// What erasures of one scope had data in.
struct Touched {
    /// The lowest and highest number of an event.
    first: u64,
    last: u64,
    facts: bool,
    votes: bool,
}

const NOTHING: Touched = Touched { first: u64::MAX, last: 0, facts: false, votes: false };

/// Keys of one column family, from the first to the last.
struct Range {
    family: &'static str,
    from: Vec<u8>,
    to: Vec<u8>,
}

impl Range {
    fn all(family: &'static str, prefix: Key) -> Self {
        let from = prefix.into_bytes();
        Self { family, to: end_of(from.clone()), from }
    }
}

/// `000123.sst` is number 123.
fn number(name: &str) -> u64 {
    let digits = name.trim_start_matches('/').split('.').next();
    digits.and_then(|digits| digits.parse().ok()).unwrap_or(0)
}

impl Store {
    /// Rewrites every file and removes every log that can have contents of these
    /// erasures, which must be purged. Returns nothing if that did not work for some, so
    /// that it has to be done again. Otherwise, [`Self::replaced_files_gone`] has to be
    /// asked. The text index is not covered.
    ///
    /// # Errors
    /// Fails if the files cannot be read, or a write is not durable.
    pub fn rewrite_files(&self, erasures: &[Unfinished]) -> Result<Option<Replaced>, StoreError> {
        self.while_log_moves(|| self.rewrite(erasures))
    }

    /// Whether the files from before are deleted. This waits only for a moment, but a
    /// read or a compaction that began before can keep them for long.
    ///
    /// # Errors
    /// Fails if the files cannot be read, or a write is not durable.
    pub fn replaced_files_gone(&self, replaced: &Replaced) -> Result<bool, StoreError> {
        let database = self.data_dir().join("db");
        // While it writes another file, RocksDB leaves deleting to its next job, which may
        // be hours away. This gives it one.
        let gone = || Ok(self.unused_files(&database)?.is_disjoint(&replaced.0));
        // Files that a checkpoint shares are not gone before it is.
        if self.has_staging()? {
            return Ok(false);
        }
        self.while_log_moves(|| {
            // Again, since one can have been made before this had the lock.
            if self.has_staging()?
                || !self.start_new_manifest(&database)?
                || !wait_until(SOON, gone)?
            {
                return Ok(false);
            }
            // Or a power loss could bring the files back.
            sync(&database)?;
            Ok(true)
        })
    }

    pub(crate) fn while_log_moves<T>(
        &self, work: impl FnOnce() -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let _moving = self.moving.lock().unwrap_or_else(PoisonError::into_inner);
        self.let_log_move(true);
        let done = work();
        let settled = self.begin().and_then(|guard| {
            // From here on the live log is again one that was written to.
            let settled = self.commit(self.probe()?);
            self.let_log_move(false);
            drop(guard);
            settled
        });
        settled.and(done)
    }

    fn rewrite(&self, erasures: &[Unfinished]) -> Result<Option<Replaced>, StoreError> {
        // A read that began before keeps what it can see from being dropped.
        let start = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let readers_gone = || {
            let oldest = self.db.property_int_value(OLDEST_SNAPSHOT_TIME)?.unwrap_or(0);
            Ok(oldest == 0 || oldest > start)
        };
        if !wait_until(PATIENCE, readers_gone)? {
            return Ok(None);
        }
        let database = self.data_dir().join("db");
        if !self.empty_logs()? {
            return Ok(None);
        }
        for range in self.together(self.touched(erasures)?)? {
            if !self.compact(&range)? {
                return Ok(None);
            }
        }
        self.note_newest_vector_set()?;
        Ok(Some(Replaced(self.unused_files(&database)?)))
    }

    /// The files with data that are replaced but not deleted yet. Those that are only
    /// being written cannot be told from them, but are used or deleted in the end.
    fn unused_files(&self, database: &Path) -> Result<BTreeSet<u64>, StoreError> {
        let files = numbers(database, "", ".sst")?;
        // Read later, so that a file that is used by now is not taken for a replaced one.
        let used = self.db.live_files()?;
        let used: BTreeSet<_> = used.iter().map(|file| number(&file.name)).collect();
        Ok(files.difference(&used).copied().collect())
    }

    /// The present manifest still names the files that were just replaced, with their first
    /// and last keys. A new one begins with the files that there are now.
    fn start_new_manifest(&self, database: &Path) -> Result<bool, StoreError> {
        let newest = manifests(database)?.last().copied().unwrap_or(0);
        {
            let _guard = self.begin()?;
            // Almost nothing is in this family, so this holds up writes only briefly.
            self.commit(self.probe()?)?;
            self.db.flush_cf(self.family(META)?)?;
            self.commit(self.probe()?)?;
        }
        wait_until(PATIENCE, || {
            let left = manifests(database)?;
            Ok(!left.is_empty() && left.iter().all(|number| *number > newest))
        })
    }

    /// Something to write that means nothing.
    pub(crate) fn probe(&self) -> Result<WriteBatch, StoreError> {
        let mut batch = WriteBatch::default();
        self.put(&mut batch, META, b"new_log", &true)?;
        Ok(batch)
    }

    /// Has all that is only in the logs written to other files, and waits until the logs are
    /// gone, or returns `false` if that takes too long.
    pub(crate) fn empty_logs(&self) -> Result<bool, StoreError> {
        let log = self.start_new_log()?;
        let database = self.data_dir().join("db");
        wait_until(PATIENCE, || Ok(wal::oldest(&database)? >= log))
    }

    /// Makes `RocksDB` write all that is only in its logs to other files, so that it
    /// removes those logs. Returns the number of the oldest that may stay.
    fn start_new_log(&self) -> Result<u64, StoreError> {
        let _guard = self.begin()?;
        let mut options = FlushOptions::default();
        // Holding up writes until it is done would take too long.
        options.set_wait(false);
        // First, so that there is something to write out, and then again, so that the new
        // log is known to be the live one.
        self.commit(self.probe()?)?;
        let vectors = self.db.cf_handle(VECTORS).map(|_| VECTORS);
        let families: Vec<_> = FAMILIES
            .into_iter()
            .chain([KNOWLEDGE, ERASURES, BELIEFS, CONTROL])
            .chain(vectors)
            .map(|name| self.family(name))
            .collect::<Result<_, _>>()?;
        self.db.flush_cfs_opt(&families, &options)?;
        self.commit(self.probe()?)?;
        Ok(self.live_log())
    }

    /// Where the contents were, for each scope once.
    fn touched(&self, erasures: &[Unfinished]) -> Result<Vec<Range>, StoreError> {
        let mut scopes: BTreeMap<(Uuid, &ScopePath), Touched> = BTreeMap::new();
        for Unfinished { tenant, erasure, .. } in erasures {
            let Erasure { scope, events_from, events_to, .. } = erasure;
            let entry = scopes.entry((*tenant, scope)).or_insert(NOTHING);
            entry.first = entry.first.min(*events_from);
            entry.last = entry.last.max(*events_to);
            entry.facts |= erasure.had_facts;
            entry.votes |= erasure.had_votes;
        }
        let sets = self.any_vector_sets()?;
        let dropped = self.dropped_vector_sets(&sets)?.into_iter();
        let mut ranges: Vec<_> = dropped.map(|set| Range::all(VECTORS, set)).collect();
        for ((tenant, scope), Touched { first, last, facts, votes }) in scopes {
            let (from, to) = (event_key(tenant, scope, first), event_key(tenant, scope, last));
            ranges.push(Range { family: EVENTS, from, to });
            let vectors = sets.iter().map(|set| Range::all(VECTORS, set.scope_key(tenant, scope)));
            ranges.extend(vectors);
            if facts {
                let kinds = [Kind::Claim, Kind::Known, Kind::ClosedByStart, Kind::ClosedByEnd];
                let under = |kind| Key::tenant(kind, tenant).text(scope.as_str());
                ranges.extend(kinds.map(|kind| Range::all(KNOWLEDGE, under(kind))));
                ranges.push(Range::all(KNOWLEDGE, Key::tenant(Kind::ClaimPlace, tenant)));
            }
            if votes {
                let under = |kind| Key::tenant(kind, tenant).text(scope.as_str());
                let kinds = [Kind::Vote, Kind::Thread, Kind::Member];
                ranges.extend(kinds.map(|kind| Range::all(BELIEFS, under(kind))));
                let of_tenant = [Kind::Belief, Kind::EventVote, Kind::Promotion, Kind::PromotedBy];
                let all = |kind| Range::all(BELIEFS, Key::tenant(kind, tenant));
                ranges.extend(of_tenant.map(all));
            }
        }
        Ok(ranges)
    }

    /// Joins ranges with keys in one file, or that file would be rewritten for each. In a
    /// small store, one file has many scopes.
    fn together(&self, mut ranges: Vec<Range>) -> Result<Vec<Range>, StoreError> {
        let files = self.db.live_files()?;
        // Files above the lowest level can span many below, which need no rewriting.
        let lowest = |family: &str| {
            let of_family = files.iter().filter(|file| file.column_family_name == family);
            of_family.map(|file| file.level).max()
        };
        ranges.sort_unstable_by(|a, b| (a.family, &a.from).cmp(&(b.family, &b.from)));
        let mut joined: Vec<Range> = Vec::new();
        for range in ranges {
            let level = lowest(range.family);
            let Some(last) = joined.last_mut().filter(|last| last.family == range.family) else {
                joined.push(range);
                continue;
            };
            let shared = files.iter().any(|file| {
                file.column_family_name == range.family
                    && Some(file.level) == level
                    && file.start_key.as_ref().is_some_and(|start| *start <= last.to)
                    && file.end_key.as_ref().is_some_and(|end| *end >= range.from)
            });
            if shared || range.from <= last.to {
                last.to = range.to.max(std::mem::take(&mut last.to));
            } else {
                joined.push(range);
            }
        }
        Ok(joined)
    }

    /// Returns `false` if a file of the range may not have been rewritten. `RocksDB` does
    /// not say when a compaction fails, but counts it.
    fn compact(&self, range: &Range) -> Result<bool, StoreError> {
        let Range { family, from, to } = range;
        // Compacting can start a new log at any moment. This waits for the present write, so
        // that no single write can see two new logs, which its check could not follow.
        drop(self.begin_last()?);
        let errors = || self.db.property_int_value(BACKGROUND_ERRORS);
        let (before, files) = (errors()?, self.db.live_files()?);
        let newest = files.iter().map(|file| number(&file.name)).max().unwrap_or(0);
        let mut options = CompactOptions::default();
        options.set_exclusive_manual_compaction(false);
        options.set_bottommost_level_compaction(BottommostLevelCompaction::Force);
        self.db.compact_range_cf_opt(self.family(family)?, Some(from), Some(to), &options);
        // A file that has keys only before and after the range is rightly left alone.
        let inside = |key: &Option<Vec<u8>>| key.as_ref().is_some_and(|k| from <= k && k <= to);
        let mut left = self.db.live_files()?;
        left.retain(|file| {
            file.column_family_name == *family
                && number(&file.name) <= newest
                && (inside(&file.start_key) || inside(&file.end_key))
        });
        let failed = errors()? != before;
        if failed || !left.is_empty() {
            let left: Vec<_> = left.iter().map(|file| (&file.name, file.level)).collect();
            tracing::warn!(family, newest, ?left, failed, "files have to be rewritten again");
        }
        Ok(!failed && left.is_empty())
    }

    /// Notes that no file has the contents of these erasures.
    ///
    /// # Errors
    /// Fails if the write is not durable.
    pub fn complete_erasures(
        &self, erasures: &[Unfinished], clock: impl FnOnce() -> Timestamp,
    ) -> Result<(), StoreError> {
        let _guard = self.begin()?;
        let at = clock();
        let mut batch = WriteBatch::default();
        for Unfinished { tenant, id, erasure } in erasures {
            let erasure = Erasure { state: ErasureState::Complete { at }, ..erasure.clone() };
            self.put(&mut batch, ERASURES, &erasure_key(*tenant, *id), &erasure)?;
            self.delete(&mut batch, ERASURES, &unfinished_key(*tenant, *id))?;
        }
        self.commit(batch)
    }
}

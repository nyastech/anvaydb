//! Reads of the job queue, which is ordered by tenant and then by due time.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::{MutexGuard, PoisonError};
use std::time::Duration;

use anvay_core::Timestamp;
use rocksdb::{IteratorMode, ReadOptions};
use uuid::Uuid;

use crate::keys::{JOBS, Key, Kind};
use crate::records::{QueueEntry, decode};
use crate::{Store, StoreError};

/// Totals over all tenants.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueueStats {
    /// Due now, including jobs whose worker was lost.
    pub ready: usize,
    /// Waiting for a retry delay to pass.
    pub delayed: usize,
    pub leased: usize,
    pub failed: usize,
    /// When the oldest unfinished job was queued.
    pub oldest: Option<Timestamp>,
}

/// The tenant, due time and event in a queue key.
fn parse(key: &[u8]) -> Result<(Uuid, Timestamp, Uuid), StoreError> {
    let part = |from: usize, to: usize| key.get(from..to).ok_or(StoreError::Corrupt);
    let id = |bytes: &[u8]| Uuid::from_slice(bytes).map_err(|_| StoreError::Corrupt);
    let due: [u8; 8] = part(17, 25)?.try_into().map_err(|_| StoreError::Corrupt)?;
    let due = i64::try_from(u64::from_be_bytes(due)).map_err(|_| StoreError::Corrupt)?;
    Ok((id(part(1, 17)?)?, Timestamp::from_micros(due), id(part(25, 41)?)?))
}

/// Limits a scan to the keys of one kind.
fn all(kind: Kind) -> ReadOptions {
    let mut options = ReadOptions::default();
    options.set_iterate_lower_bound(vec![kind as u8]);
    options.set_iterate_upper_bound(vec![kind as u8 + 1]);
    options
}

/// The start of the keys of a tenant's jobs that are due at `due` or later.
fn queue_prefix(tenant: Uuid, due: Timestamp) -> Vec<u8> {
    let due = u64::try_from(due.as_micros()).unwrap_or(0);
    Key::tenant(Kind::Queue, tenant).number(due).into_bytes()
}

pub fn queue_key(tenant: Uuid, event_id: Uuid, due: Timestamp) -> Vec<u8> {
    [queue_prefix(tenant, due).as_slice(), event_id.as_bytes()].concat()
}

/// What a job change did to its queue entry. Pass it to [`Store::requeue`]
/// once the change is committed.
#[must_use]
pub struct QueueChange {
    pub tenant: Uuid,
    pub removed: bool,
    pub added: Option<Timestamp>,
}

/// One tenant's part of the queue.
struct Waiting {
    /// How many entries it has.
    entries: usize,
    /// No entry is due before this. `RocksDB` steps over every entry deleted
    /// lately, so a scan that began at the tenant's first key would slow down
    /// with each finished job.
    from: Timestamp,
}

/// A summary of the stored queue, rebuilt at every start. It only decides where
/// to look: the stored entries decide what is found. It changes only under the
/// coordinator lock, and only after the entries it describes are committed.
#[derive(Default)]
pub struct QueueIndex {
    tenants: BTreeMap<Uuid, Waiting>,
    /// The tenant served last. The next claim starts after it.
    last: Uuid,
}

impl QueueIndex {
    fn apply(&mut self, change: &QueueChange) {
        if let Some(due) = change.added {
            let empty = Waiting { entries: 0, from: due };
            let waiting = self.tenants.entry(change.tenant).or_insert(empty);
            waiting.entries += 1;
            waiting.from = waiting.from.min(due);
        }
        if change.removed
            && let Some(waiting) = self.tenants.get_mut(&change.tenant)
        {
            waiting.entries -= 1;
            if waiting.entries == 0 {
                self.tenants.remove(&change.tenant);
            }
        }
    }

    /// Tenants with something that may be due, starting after the last served.
    fn candidates(&self, now: Timestamp) -> impl Iterator<Item = (Uuid, Timestamp)> {
        let after = (Bound::Excluded(self.last), Bound::Unbounded);
        self.tenants
            .range(after)
            .chain(self.tenants.range(..=self.last))
            .filter(move |(_, waiting)| waiting.from <= now)
            .map(|(tenant, waiting)| (*tenant, waiting.from))
    }
}

impl Store {
    fn queue(&self) -> MutexGuard<'_, QueueIndex> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reads the stored queue into the index. Called once, at startup.
    pub(crate) fn load_queue(&self) -> Result<(), StoreError> {
        let mut index = QueueIndex::default();
        let mode = IteratorMode::Start;
        for entry in self.db.iterator_cf_opt(self.family(JOBS)?, all(Kind::Queue), mode) {
            let (tenant, due, _) = parse(&entry?.0)?;
            index.apply(&QueueChange { tenant, removed: false, added: Some(due) });
        }
        *self.queue() = index;
        Ok(())
    }

    /// Notes committed changes. The caller must still hold the coordinator lock.
    pub(crate) fn requeue(&self, changes: impl IntoIterator<Item = QueueChange>) {
        let mut index = self.queue();
        for change in changes {
            index.apply(&change);
        }
    }

    /// Whether [`Self::exchange`] might find work. It takes no write lock, so an
    /// idle worker does not hold up writes. It is never wrongly false.
    #[must_use]
    pub fn may_have_due_job(&self, now: Timestamp) -> bool {
        self.queue().candidates(now).next().is_some()
    }

    /// Up to `limit` due jobs, one from each tenant in turn. The caller must hold
    /// the coordinator lock.
    pub(crate) fn due_jobs(
        &self, now: Timestamp, limit: usize,
    ) -> Result<Vec<(Uuid, Uuid)>, StoreError> {
        let mut index = self.queue();
        let candidates: Vec<_> = index.candidates(now).collect();
        let mut tenants = Vec::new();
        for (tenant, from) in candidates {
            if tenants.len() == limit {
                break;
            }
            let jobs = self.due_for(tenant, from, now, limit)?;
            if let Some(waiting) = index.tenants.get_mut(&tenant) {
                // With nothing due, every entry is later than now.
                let later = now.plus(Duration::from_micros(1));
                waiting.from = jobs.first().map_or(later, |(due, _)| *due);
            }
            if !jobs.is_empty() {
                tenants.push((tenant, jobs.into_iter()));
            }
        }
        if let Some((tenant, _)) = tenants.last() {
            index.last = *tenant;
        }
        drop(index);
        let mut due = Vec::new();
        for _ in 0..limit {
            for (tenant, jobs) in &mut tenants {
                due.extend(jobs.next().map(|(_, event_id)| (*tenant, event_id)));
            }
        }
        due.truncate(limit);
        Ok(due)
    }

    fn due_for(
        &self, tenant: Uuid, from: Timestamp, now: Timestamp, limit: usize,
    ) -> Result<Vec<(Timestamp, Uuid)>, StoreError> {
        let mut options = ReadOptions::default();
        options.set_iterate_lower_bound(queue_prefix(tenant, from));
        options.set_iterate_upper_bound(queue_prefix(tenant, now.plus(Duration::from_micros(1))));
        let entries = self.db.iterator_cf_opt(self.family(JOBS)?, options, IteratorMode::Start);
        let mut jobs = Vec::new();
        for entry in entries.take(limit) {
            let (_, due, event_id) = parse(&entry?.0)?;
            jobs.push((due, event_id));
        }
        Ok(jobs)
    }

    /// Counts the unfinished and failed jobs of all tenants.
    ///
    /// # Errors
    /// Fails if a scan fails.
    pub fn queue_stats(&self, now: Timestamp) -> Result<QueueStats, StoreError> {
        // One view, so a job changing meanwhile is counted exactly once.
        let view = self.snapshot();
        let family = self.family(JOBS)?;
        let mut stats = QueueStats::default();
        for entry in view.iterator_cf_opt(family, all(Kind::Queue), IteratorMode::Start) {
            let (key, value) = entry?;
            let QueueEntry { queued_at, leased } = decode(&value)?;
            if parse(&key)?.1 <= now {
                stats.ready += 1;
            } else if leased {
                stats.leased += 1;
            } else {
                stats.delayed += 1;
            }
            stats.oldest = Some(stats.oldest.map_or(queued_at, |oldest| oldest.min(queued_at)));
        }
        for entry in view.iterator_cf_opt(family, all(Kind::FailedJob), IteratorMode::Start) {
            entry?;
            stats.failed += 1;
        }
        Ok(stats)
    }
}

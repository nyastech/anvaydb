//! Reads of the job queue, which is ordered by tenant and then by due time.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::sync::{MutexGuard, PoisonError};

use anvay_core::{JobPolicy, Timestamp};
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

/// Times before 1970 all sort first. No real clock produces one.
fn clamp(due: Timestamp) -> Timestamp {
    due.max(Timestamp::from_micros(0))
}

pub fn queue_key(tenant: Uuid, event_id: Uuid, due: Timestamp) -> Vec<u8> {
    let due = u64::try_from(due.as_micros()).unwrap_or(0);
    Key::tenant(Kind::Queue, tenant).number(due).fixed(event_id.as_bytes()).into_bytes()
}

/// What a job change did to its queue entry. Pass it to [`Store::requeue`]
/// once the change is committed.
#[must_use]
pub struct QueueChange {
    pub tenant: Uuid,
    pub event_id: Uuid,
    pub removed: Option<Timestamp>,
    pub added: Option<Timestamp>,
}

/// A queue entry that may be claimed.
#[derive(Clone, Copy)]
pub struct Due {
    pub tenant: Uuid,
    pub event_id: Uuid,
    pub at: Timestamp,
}

type Waiting = BTreeSet<(Timestamp, Uuid)>;

/// The stored queue's order, kept in memory because `RocksDB` steps over every
/// recently deleted entry when it scans. It is rebuilt at every start, and
/// changes only under the coordinator lock, once the stored entries have.
#[derive(Default)]
pub struct QueueIndex {
    /// Only tenants with entries.
    tenants: BTreeMap<Uuid, Waiting>,
    /// The tenant served last. The next claim starts after it.
    last: Uuid,
}

/// No job is ever told to wait longer than this. One that is due later was
/// queued while the clock was wrong, and would otherwise be stuck until then.
fn latest(now: Timestamp, policy: &JobPolicy) -> Timestamp {
    now.plus(policy.max_delay.max(policy.lease))
}

impl QueueIndex {
    fn apply(&mut self, change: &QueueChange) {
        let QueueChange { tenant, event_id, removed, added } = *change;
        // As stored, so that the index is the same after a restart.
        let (removed, added) = (removed.map(clamp), added.map(clamp));
        let waiting = self.tenants.entry(tenant).or_default();
        if let Some(due) = removed {
            waiting.remove(&(due, event_id));
        }
        if let Some(due) = added {
            waiting.insert((due, event_id));
        }
        if waiting.is_empty() {
            self.tenants.remove(&tenant);
        }
    }

    /// Tenants with something to claim, starting after the last served.
    fn candidates(
        &self, now: Timestamp, latest: Timestamp,
    ) -> impl Iterator<Item = (Uuid, &Waiting)> {
        let after = (Bound::Excluded(self.last), Bound::Unbounded);
        self.tenants
            .range(after)
            .chain(self.tenants.range(..=self.last))
            .filter(move |(_, waiting)| {
                waiting.first().is_some_and(|(due, _)| *due <= now)
                    || waiting.last().is_some_and(|(due, _)| *due > latest)
            })
            .map(|(tenant, waiting)| (*tenant, waiting))
    }

    fn due(&mut self, now: Timestamp, latest: Timestamp, limit: usize) -> Vec<Due> {
        let tenants: Vec<_> = self.candidates(now, latest).take(limit).collect();
        let mut queues: Vec<_> = tenants
            .iter()
            .map(|(tenant, waiting)| {
                let ready = waiting.iter().take_while(|(due, _)| *due <= now);
                let misdated = waiting.iter().rev().take_while(|(due, _)| *due > latest);
                let entry = |(at, event_id): &(Timestamp, Uuid)| (*tenant, *event_id, *at);
                ready.chain(misdated).map(entry)
            })
            .collect();
        let mut found = Vec::new();
        while found.len() < limit {
            let before = found.len();
            found.extend(queues.iter_mut().filter_map(Iterator::next));
            if found.len() == before {
                break;
            }
        }
        found.truncate(limit);
        let last = tenants.last().map(|(tenant, _)| *tenant);
        self.last = last.unwrap_or(self.last);
        found.into_iter().map(|(tenant, event_id, at)| Due { tenant, event_id, at }).collect()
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
            let (tenant, due, event_id) = parse(&entry?.0)?;
            index.apply(&QueueChange { tenant, event_id, removed: None, added: Some(due) });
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

    /// Whether [`Self::exchange`] would find work. It takes no write lock, so an
    /// idle worker does not hold up writes.
    #[must_use]
    pub fn has_due_job(&self, now: Timestamp, policy: &JobPolicy) -> bool {
        self.queue().candidates(now, latest(now, policy)).next().is_some()
    }

    /// Up to `limit` jobs to claim, one from each tenant in turn. The caller must
    /// hold the coordinator lock.
    pub(crate) fn due_jobs(&self, now: Timestamp, policy: &JobPolicy, limit: usize) -> Vec<Due> {
        self.queue().due(now, latest(now, policy), limit)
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

//! What callers may see and do about background work.

use anvay_core::{Action, ScopePath, Timestamp};
use rocksdb::{Direction, IteratorMode, WriteBatch};
use uuid::Uuid;

use crate::jobs::failed_key;
use crate::keys::JOBS;
use crate::records::{EventLocation, Job, JobState};
use crate::{Identity, Store, StoreError};

/// Failed jobs of one scope, oldest event first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedPage {
    pub jobs: Vec<(Uuid, Job)>,
    pub more: bool,
}

impl Store {
    /// The event's location if the caller may do `action` with it. An event that
    /// does not exist and one the caller may not touch look the same.
    pub(crate) fn permitted(
        &self, identity: &Identity, event_id: Uuid, action: Action,
        clock: impl FnOnce() -> Timestamp,
    ) -> Result<Option<EventLocation>, StoreError> {
        let Some(location) = self.location(identity.tenant(), event_id)? else { return Ok(None) };
        match self.check_access(identity, &location.scope, action, clock) {
            Ok(()) => Ok(Some(location)),
            Err(StoreError::Denied) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The state of an event's background work, for callers who may look up the
    /// event. Returns `None` for any other event.
    ///
    /// # Errors
    /// Fails only when a record cannot be read.
    pub fn job_status(
        &self, identity: &Identity, event_id: Uuid, clock: impl FnOnce() -> Timestamp,
    ) -> Result<Option<Job>, StoreError> {
        match self.permitted(identity, event_id, Action::Lookup, clock)? {
            Some(_) => self.job(identity.tenant(), event_id),
            None => Ok(None),
        }
    }

    /// Lists up to `limit` failed jobs of one scope, after event `after`.
    ///
    /// # Errors
    /// Returns [`StoreError::Denied`] unless the caller may operate the scope.
    pub fn failed_jobs(
        &self, identity: &Identity, scope: &ScopePath, after: Option<Uuid>, limit: usize,
        clock: impl FnOnce() -> Timestamp,
    ) -> Result<FailedPage, StoreError> {
        self.check_access(identity, scope, Action::Operate, clock)?;
        let tenant = identity.tenant();
        let start = failed_key(tenant, scope, after.unwrap_or_default());
        let prefix = start.len() - after.unwrap_or_default().as_bytes().len();
        let mode = IteratorMode::From(&start, Direction::Forward);
        let mut page = FailedPage { jobs: Vec::new(), more: false };
        for entry in self.db.iterator_cf(self.family(JOBS)?, mode) {
            let (key, _) = entry?;
            let Some((_, id)) =
                key.split_at_checked(prefix).filter(|(head, _)| start.starts_with(head))
            else {
                break;
            };
            let event_id = Uuid::from_slice(id).map_err(|_| StoreError::Corrupt)?;
            if after == Some(event_id) {
                continue;
            }
            if page.jobs.len() == limit {
                page.more = true;
                break;
            }
            // It may have been replayed since the scan began.
            // An erased event keeps its job until it is purged.
            if !self.is_erased(tenant, event_id)?
                && let Some(job) = self.job(tenant, event_id)?
                && matches!(job.state, JobState::Failed { .. })
            {
                page.jobs.push((event_id, job));
            }
        }
        Ok(page)
    }

    /// Queues a failed job again with fresh attempts. Returns `None` for an
    /// event that the caller may not operate.
    ///
    /// # Errors
    /// Returns [`StoreError::JobNotFailed`], changing nothing, for any other job.
    pub fn replay_job(
        &self, identity: &Identity, event_id: Uuid, clock: impl FnOnce() -> Timestamp,
    ) -> Result<Option<()>, StoreError> {
        let _guard = self.begin()?;
        let now = clock();
        let tenant = identity.tenant();
        let Some(location) = self.permitted(identity, event_id, Action::Operate, || now)? else {
            return Ok(None);
        };
        let job = self.job(tenant, event_id)?;
        let job = job.ok_or(StoreError::Inconsistent("event has no job"))?;
        if !matches!(job.state, JobState::Failed { .. }) {
            return Err(StoreError::JobNotFailed);
        }
        // The generation carries on, so no earlier claim can match a later one.
        let next = Job { generation: job.generation, ..Job::new(now) };
        let mut batch = WriteBatch::default();
        let scope = &location.scope;
        let queued = self.put_job(&mut batch, tenant, event_id, scope, Some(&job), &next)?;
        self.commit(batch)?;
        self.requeue([queued]);
        Ok(Some(()))
    }
}

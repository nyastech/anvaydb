//! Job state changes. See `docs/decisions/0005-jobs.md`.

use std::collections::BTreeSet;

use anvay_core::{Fingerprint, JobError, JobPolicy, ScopePath, Timestamp};
use rocksdb::WriteBatch;
use uuid::Uuid;

use crate::keys::{JOBS, Key, Kind, META, PIPELINE};
use crate::queue::{QueueChange, queue_key};
use crate::records::{Event, Job, JobState, QueueEntry};
use crate::{ExchangeRequest, Store, StoreError};

/// One worker's hold on one job. Passing it back proves which claim it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lease {
    pub tenant: Uuid,
    pub event_id: Uuid,
    pub worker: Uuid,
    pub generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Done(Fingerprint),
    Failed(JobError),
    /// Give the job back unfinished, without using up the attempt.
    Release,
}

#[derive(Debug, Clone, Copy)]
pub struct Finished {
    pub lease: Lease,
    pub outcome: Outcome,
}

/// What one call to [`Store::exchange`] did.
#[derive(Debug, Default)]
pub struct Exchange {
    /// For each finished job in order, its new state, or `None` if the lease no
    /// longer counted and nothing was changed.
    pub finished: Vec<Option<JobState>>,
    pub claimed: Vec<Lease>,
    /// Jobs that ran out of attempts because their workers were lost.
    pub abandoned: usize,
}

/// An exchange that is in a batch but not committed.
pub struct Prepared {
    pub done: Exchange,
    pub queue: Vec<QueueChange>,
}

fn job_key(tenant: Uuid, event_id: Uuid) -> Vec<u8> {
    Key::tenant(Kind::Job, tenant).fixed(event_id.as_bytes()).into_bytes()
}

pub fn failed_key(tenant: Uuid, scope: &ScopePath, event_id: Uuid) -> Vec<u8> {
    let key = Key::tenant(Kind::FailedJob, tenant).text(scope.as_str());
    key.fixed(event_id.as_bytes()).into_bytes()
}

impl Job {
    pub(crate) const fn new(now: Timestamp) -> Self {
        Self {
            state: JobState::Pending { due: now },
            generation: 0,
            attempts: 0,
            revision: 0,
            pipeline: 0,
            queued_at: now,
            error: None,
        }
    }

    /// When a worker may next claim it. A lease that expires can be taken over.
    const fn due(&self) -> Option<Timestamp> {
        match self.state {
            JobState::Pending { due } => Some(due),
            JobState::Leased { expires_at, .. } => Some(expires_at),
            JobState::Done { .. } | JobState::Failed { .. } | JobState::Cancelled => None,
        }
    }

    /// The job after `outcome`, which the current lease holder reported.
    fn finish(self, event_id: Uuid, outcome: Outcome, policy: &JobPolicy, now: Timestamp) -> Self {
        match outcome {
            Outcome::Done(result) => {
                Self { state: JobState::Done { at: now, result }, error: None, ..self }
            }
            Outcome::Release => Self {
                state: JobState::Pending { due: now },
                attempts: self.attempts.saturating_sub(1),
                ..self
            },
            Outcome::Failed(error) => {
                let last = error.is_permanent() || self.attempts >= policy.max_attempts;
                let state = if last {
                    JobState::Failed { at: now }
                } else {
                    let due = now.plus(policy.delay(event_id, self.attempts));
                    JobState::Pending { due }
                };
                Self { state, error: Some(error), ..self }
            }
        }
    }
}

impl Store {
    /// Declares which version of the processing is current. Work claimed under
    /// another version can no longer be completed.
    ///
    /// # Errors
    /// Fails if the change is not durable.
    pub fn set_pipeline(&self, version: u32) -> Result<(), StoreError> {
        let _guard = self.begin()?;
        if self.pipeline()? == version {
            return self.confirm_durable();
        }
        let mut batch = WriteBatch::default();
        self.put(&mut batch, META, PIPELINE, &version)?;
        self.commit(batch)
    }

    fn pipeline(&self) -> Result<u32, StoreError> {
        Ok(self.get(META, PIPELINE)?.unwrap_or(0))
    }

    /// Records finished work and claims up to `claim` due jobs for `worker`, all
    /// in one synced batch. Tenants take turns.
    ///
    /// # Errors
    /// Fails without a known outcome if the batch is not durable.
    pub fn exchange(
        &self, worker: Uuid, finished: &[Finished], claim: usize, policy: &JobPolicy,
        clock: impl FnOnce() -> Timestamp,
    ) -> Result<Exchange, StoreError> {
        let finished = finished.to_vec();
        self.exchange_now(&ExchangeRequest { worker, finished, claim, policy: *policy }, clock)
    }

    pub(crate) fn exchange_now(
        &self, request: &ExchangeRequest, clock: impl FnOnce() -> Timestamp,
    ) -> Result<Exchange, StoreError> {
        let _guard = self.begin()?;
        // Read after any wait for the lock, or an expired lease could still count.
        let now = clock();
        let mut batch = WriteBatch::default();
        let Prepared { done, queue } = self.prepare_exchange(&mut batch, request, now)?;
        if !batch.is_empty() {
            self.commit(batch)?;
            self.requeue(queue);
        }
        Ok(done)
    }

    /// Adds an exchange to an empty batch. The caller must hold the coordinator
    /// lock until the batch is committed and the queue changes are noted.
    pub(crate) fn prepare_exchange(
        &self, batch: &mut WriteBatch, request: &ExchangeRequest, now: Timestamp,
    ) -> Result<Prepared, StoreError> {
        let ExchangeRequest { worker, finished, claim, policy } = request;
        let mut done = Exchange::default();
        let mut queue = Vec::new();
        // The batch is not readable yet, so a repeat would look valid again.
        let mut seen = BTreeSet::new();
        for Finished { lease, outcome } in finished {
            let state = if seen.contains(&(lease.tenant, lease.event_id)) {
                None
            } else {
                self.finish((batch, &mut queue), lease, *outcome, policy, now)?
            };
            if state.is_some() {
                seen.insert((lease.tenant, lease.event_id));
            }
            done.finished.push(state);
        }
        for (tenant, event_id) in self.due_jobs(now, *claim)? {
            let job = (tenant, event_id, *worker);
            queue.push(self.claim(batch, job, policy, now, &mut done)?);
        }
        Ok(Prepared { done, queue })
    }

    /// Returns `None`, changing nothing, unless the lease is still in force and
    /// what the worker read is still current.
    fn finish(
        &self, (batch, queue): (&mut WriteBatch, &mut Vec<QueueChange>), lease: &Lease,
        outcome: Outcome, policy: &JobPolicy, now: Timestamp,
    ) -> Result<Option<JobState>, StoreError> {
        let Lease { tenant, event_id, .. } = *lease;
        let Some(job) = self.job(tenant, event_id)? else { return Ok(None) };
        let held = matches!(job.state, JobState::Leased { worker, expires_at }
            if worker == lease.worker && now < expires_at);
        if !held || job.generation != lease.generation || job.pipeline != self.pipeline()? {
            return Ok(None);
        }
        let Some(location) = self.location(tenant, event_id)? else { return Ok(None) };
        if location.sequence != job.revision {
            return Ok(None);
        }
        let next = job.finish(event_id, outcome, policy, now);
        queue.push(self.put_job(batch, tenant, event_id, &location.scope, Some(&job), &next)?);
        Ok(Some(next.state))
    }

    fn claim(
        &self, batch: &mut WriteBatch, (tenant, event_id, worker): (Uuid, Uuid, Uuid),
        policy: &JobPolicy, now: Timestamp, done: &mut Exchange,
    ) -> Result<QueueChange, StoreError> {
        let job =
            self.job(tenant, event_id)?.ok_or(StoreError::Inconsistent("queued job is missing"))?;
        let Some(location) = self.location(tenant, event_id)? else {
            let next = Job { state: JobState::Cancelled, ..job };
            return self.replace_queued(batch, tenant, event_id, Some(&job), &next);
        };
        let lost = matches!(job.state, JobState::Leased { .. });
        let error = if lost { Some(JobError::WorkerLost) } else { job.error };
        let mut next = Job { error, ..job };
        if job.attempts >= policy.max_attempts {
            next.state = JobState::Failed { at: now };
            done.abandoned += 1;
        } else {
            next.state = JobState::Leased { worker, expires_at: now.plus(policy.lease) };
            next.generation += 1;
            next.attempts += 1;
            next.revision = location.sequence;
            next.pipeline = self.pipeline()?;
            let generation = next.generation;
            done.claimed.push(Lease { tenant, event_id, worker, generation });
        }
        self.put_job(batch, tenant, event_id, &location.scope, Some(&job), &next)
    }

    pub(crate) fn job(&self, tenant: Uuid, event_id: Uuid) -> Result<Option<Job>, StoreError> {
        self.get(JOBS, &job_key(tenant, event_id))
    }

    /// The event a lease is for, or `None` if it was removed.
    ///
    /// # Errors
    /// Fails if the event cannot be read.
    pub fn leased_event(&self, lease: &Lease) -> Result<Option<Event>, StoreError> {
        let Some(location) = self.location(lease.tenant, lease.event_id)? else {
            return Ok(None);
        };
        self.event_at(lease.tenant, &location)
    }

    /// Writes a job along with its queue and failed-list entries. Every change
    /// goes through here or [`Self::replace_queued`], so they always agree.
    pub(crate) fn put_job(
        &self, batch: &mut WriteBatch, tenant: Uuid, event_id: Uuid, scope: &ScopePath,
        old: Option<&Job>, new: &Job,
    ) -> Result<QueueChange, StoreError> {
        let failed = |job: &Job| matches!(job.state, JobState::Failed { .. });
        let key = failed_key(tenant, scope, event_id);
        if old.is_some_and(failed) {
            self.delete(batch, JOBS, &key)?;
        }
        if failed(new) {
            self.put(batch, JOBS, &key, &true)?;
        }
        self.replace_queued(batch, tenant, event_id, old, new)
    }

    /// Writes a job along with its queue entry. On its own this is only for jobs
    /// that neither were nor become failed, since that list needs the scope.
    fn replace_queued(
        &self, batch: &mut WriteBatch, tenant: Uuid, event_id: Uuid, old: Option<&Job>, new: &Job,
    ) -> Result<QueueChange, StoreError> {
        let (old, added) = (old.and_then(Job::due), new.due());
        if let Some(due) = old {
            self.delete(batch, JOBS, &queue_key(tenant, event_id, due))?;
        }
        if let Some(due) = added {
            let leased = matches!(new.state, JobState::Leased { .. });
            let entry = QueueEntry { queued_at: new.queued_at, leased };
            self.put(batch, JOBS, &queue_key(tenant, event_id, due), &entry)?;
        }
        self.put(batch, JOBS, &job_key(tenant, event_id), new)?;
        Ok(QueueChange { tenant, removed: old.is_some(), added })
    }
}

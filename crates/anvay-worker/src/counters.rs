use std::sync::atomic::{AtomicU64, Ordering};

use anvay_storage::{Exchange, Finished, JobState, Outcome};

/// What a worker has done since it started.
#[derive(Debug, Default)]
pub struct Counters {
    claimed: AtomicU64,
    completed: AtomicU64,
    retried: AtomicU64,
    failed: AtomicU64,
    released: AtomicU64,
    rejected: AtomicU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Totals {
    /// Attempts started.
    pub claimed: u64,
    pub completed: u64,
    /// Failed attempts that will be tried again.
    pub retried: u64,
    /// Jobs given up on.
    pub failed: u64,
    /// Attempts given back when the worker stopped.
    pub released: u64,
    /// Answers that came too late or for outdated work, and changed nothing.
    pub rejected: u64,
}

fn add(counter: &AtomicU64, count: usize) {
    counter.fetch_add(count as u64, Ordering::Relaxed);
}

impl Counters {
    pub(crate) fn record(&self, finished: &[Finished], exchange: &Exchange) {
        for (job, state) in finished.iter().zip(&exchange.finished) {
            let counter = match (state, job.outcome) {
                (None, _) => &self.rejected,
                (Some(JobState::Done { .. }), _) => &self.completed,
                (Some(JobState::Failed { .. }), _) => &self.failed,
                (Some(_), Outcome::Release) => &self.released,
                (Some(_), _) => &self.retried,
            };
            add(counter, 1);
        }
        add(&self.claimed, exchange.claimed.len());
        add(&self.failed, exchange.abandoned);
    }

    #[must_use]
    pub fn totals(&self) -> Totals {
        let read = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        Totals {
            claimed: read(&self.claimed),
            completed: read(&self.completed),
            retried: read(&self.retried),
            failed: read(&self.failed),
            released: read(&self.released),
            rejected: read(&self.rejected),
        }
    }
}

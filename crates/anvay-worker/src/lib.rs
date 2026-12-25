//! Runs background jobs inside the server process. See
//! `docs/decisions/0005-jobs.md`.

mod counters;
mod worker;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anvay_core::{Fingerprint, JobError, JobPolicy, Timestamp};
use anvay_storage::Event;
pub use counters::{Counters, Totals};
pub use worker::Worker;

/// Turns one event into its result. It may run more than once for an event, for
/// example after a crash, and is dropped if it takes too long.
pub trait Processor: Send + Sync + 'static {
    /// Raise this whenever the results change.
    const VERSION: u32;

    fn process(&self, event: Event) -> impl Future<Output = Result<Fingerprint, JobError>> + Send;
}

/// Reads the stored event back and fingerprints it. The text index follows the
/// change log instead, so that an event is never searchable twice.
pub struct Fingerprinter;

impl Processor for Fingerprinter {
    const VERSION: u32 = 1;

    async fn process(&self, event: Event) -> Result<Fingerprint, JobError> {
        // A large event takes long enough to hold up other tasks.
        tokio::task::spawn_blocking(move || event.request.fingerprint())
            .await
            .map_err(|_| JobError::Crashed)?
            .map_err(|_| JobError::Unreadable)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Options {
    pub policy: JobPolicy,
    /// Jobs that may run at once. Each may hold a decoded event in memory.
    pub concurrency: usize,
    /// How long an idle worker waits before looking for work again. Waiting
    /// also groups new jobs, so they need fewer synced writes.
    pub poll: Duration,
    /// How long running jobs may continue once the worker is told to stop.
    pub grace: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            policy: JobPolicy::default(),
            concurrency: 8,
            poll: Duration::from_millis(200),
            grace: Duration::from_secs(5),
        }
    }
}

/// The system clock.
#[must_use]
pub fn now() -> Timestamp {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    Timestamp::from_micros(i64::try_from(elapsed.as_micros()).unwrap_or(i64::MAX))
}

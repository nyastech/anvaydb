use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anvay_core::JobError;
use anvay_storage::{Exchange, ExchangeRequest, Finished, Lease, Outcome, Store, StoreError};
use tokio::sync::oneshot;
use tokio::task::{self, JoinError, JoinHandle, JoinSet, spawn_blocking};
use tokio::time::{Instant, sleep_until, timeout, timeout_at};
use uuid::Uuid;

use crate::{Counters, Options, Processor, now};

/// How long a busy worker waits for a capture to carry its changes. A steady
/// stream of captures brings one within this time, and otherwise it costs little.
const BUSY_PATIENCE: Duration = Duration::from_millis(5);

/// A running worker. Dropping it abandons its jobs, as a crash would.
pub struct Worker {
    counters: Arc<Counters>,
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
    abort: AbortOnDrop,
}

struct AbortOnDrop(task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Worker {
    /// Starts processing jobs with `processor`.
    ///
    /// # Errors
    /// Fails if the store cannot be written.
    pub async fn start<P: Processor>(
        store: Arc<Store>, processor: P, options: Options,
    ) -> Result<Self, StoreError> {
        let shared = Arc::clone(&store);
        blocking(move || shared.set_pipeline(P::VERSION)).await?;
        let counters = Arc::new(Counters::default());
        let (stop, stopped) = oneshot::channel();
        let runner = Runner {
            store,
            processor: Arc::new(processor),
            options,
            id: Uuid::now_v7(),
            counters: Arc::clone(&counters),
            running: JoinSet::new(),
            leases: HashMap::new(),
            finished: Vec::new(),
            busy: false,
        };
        let task = tokio::spawn(runner.run(stopped));
        let abort = AbortOnDrop(task.abort_handle());
        Ok(Self { counters, stop, task, abort })
    }

    #[must_use]
    pub fn counters(&self) -> Arc<Counters> {
        Arc::clone(&self.counters)
    }

    /// Claims nothing more, gives running jobs a moment to finish and releases
    /// the others, so that the next start can take them at once.
    pub async fn stop(self) {
        let _ = self.stop.send(());
        if self.task.await.is_err() {
            tracing::error!("the worker ended unexpectedly");
        }
        drop(self.abort);
    }
}

async fn blocking<T: Send + 'static>(
    call: impl FnOnce() -> Result<T, StoreError> + Send + 'static,
) -> Result<T, StoreError> {
    spawn_blocking(call).await.unwrap_or(Err(StoreError::Inconsistent("a storage call panicked")))
}

struct Runner<P> {
    store: Arc<Store>,
    processor: Arc<P>,
    options: Options,
    id: Uuid,
    counters: Arc<Counters>,
    running: JoinSet<Outcome>,
    leases: HashMap<task::Id, Lease>,
    /// Outcomes not yet stored.
    finished: Vec<Finished>,
    busy: bool,
}

/// One attempt at one job.
async fn attempt<P: Processor>(
    store: Arc<Store>, processor: Arc<P>, lease: Lease, limit: Duration,
) -> Outcome {
    let work = async {
        match blocking(move || store.leased_event(&lease)).await {
            Ok(Some(event)) => match processor.process(event).await {
                Ok(result) => Outcome::Done(result),
                Err(error) => Outcome::Failed(error),
            },
            // The event is gone, so nothing is stored whatever this returns.
            Ok(None) => Outcome::Release,
            Err(StoreError::Corrupt) => Outcome::Failed(JobError::Unreadable),
            Err(_) => Outcome::Failed(JobError::Unavailable),
        }
    };
    timeout(limit, work).await.unwrap_or(Outcome::Failed(JobError::Timeout))
}

impl<P: Processor> Runner<P> {
    async fn run(mut self, mut stop: oneshot::Receiver<()>) {
        let mut next_poll = Instant::now();
        loop {
            // Finished work frees places, so new work is claimed with it.
            if !self.finished.is_empty() || Instant::now() >= next_poll {
                next_poll = Instant::now() + self.options.poll;
                let free = self.options.concurrency.saturating_sub(self.running.len());
                if let Err(error) = self.exchange(free).await {
                    tracing::error!(%error, "background work could not be stored");
                    if !self.store.is_writable() {
                        // Only a restart helps, and readiness already reports it.
                        return;
                    }
                    // Outcomes are kept and sent again, but not in a tight loop.
                    tokio::select! {
                        _ = &mut stop => break,
                        () = sleep_until(next_poll) => {}
                    }
                }
            }
            tokio::select! {
                biased;
                _ = &mut stop => break,
                Some(ended) = self.running.join_next_with_id() => self.collect(ended),
                () = sleep_until(next_poll) => {}
            }
        }
        self.finish().await;
    }

    /// Notes one ended attempt and any others that are ready, so that one write
    /// can cover them all.
    fn collect(&mut self, ended: Result<(task::Id, Outcome), JoinError>) {
        let mut ended = Some(ended);
        while let Some(result) = ended {
            let (id, outcome) = match result {
                Ok(ended) => ended,
                Err(error) => (error.id(), Outcome::Failed(JobError::Crashed)),
            };
            if let Some(lease) = self.leases.remove(&id) {
                self.finished.push(Finished { lease, outcome });
            }
            ended = self.running.try_join_next_with_id();
        }
    }

    /// Stores outcomes and starts up to `claim` new jobs.
    async fn exchange(&mut self, claim: usize) -> Result<(), StoreError> {
        if claim == 0 && self.finished.is_empty() {
            return Ok(()); // Every place is taken, and nothing has changed.
        }
        let store = Arc::clone(&self.store);
        let (finished, policy) = (self.finished.clone(), self.options.policy);
        let request = ExchangeRequest { worker: self.id, finished, claim, policy };
        let patience = if self.busy { BUSY_PATIENCE } else { self.options.poll };
        let done = blocking(move || {
            if request.finished.is_empty() && !store.has_due_job(now(), &request.policy) {
                return Ok(Exchange::default());
            }
            store.exchange_shared(&request, patience, now)
        })
        .await?;
        self.counters.record(&self.finished, &done);
        self.finished.clear();
        // Every free place was filled, so more is probably waiting.
        self.busy = claim > 0 && done.claimed.len() == claim;
        for lease in done.claimed {
            // Ends before the lease does, leaving time to store the outcome.
            let limit = policy.lease * 3 / 4;
            let (store, processor) = (Arc::clone(&self.store), Arc::clone(&self.processor));
            let task = self.running.spawn(attempt(store, processor, lease, limit));
            self.leases.insert(task.id(), lease);
        }
        Ok(())
    }

    async fn finish(&mut self) {
        let deadline = Instant::now() + self.options.grace;
        while let Ok(Some(ended)) = timeout_at(deadline, self.running.join_next_with_id()).await {
            self.collect(ended);
        }
        self.running.abort_all();
        let left = self.leases.drain();
        self.finished.extend(left.map(|(_, lease)| Finished { lease, outcome: Outcome::Release }));
        if self.finished.is_empty() {
            return;
        }
        if let Err(error) = self.exchange(0).await {
            tracing::error!(%error, "unfinished jobs were not released; their leases will expire");
        }
    }
}

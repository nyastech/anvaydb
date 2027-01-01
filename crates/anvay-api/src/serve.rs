use std::sync::Arc;
use std::time::Duration;

use anvay_backup::BackupError;
use anvay_index::TextIndex;
use anvay_storage::{Store, StoreError};
use anvay_worker::{Options, Processor, Worker};
use axum::Router;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

use crate::access::AccessSocket;
use crate::backups::{self, Backups};
use crate::indexer::Indexer;
use crate::limits::LimitedListener;
use crate::purger::Purger;
use crate::tls::Tls;
use crate::{Limits, Models, embedder, metrics};

/// How long open requests may take to finish once the server is told to stop.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
/// How long jobs may take to end after an error. Each has a limit of its own, but not for a
/// disk that hangs.
const AFTER_ERROR: Duration = Duration::from_secs(10);

/// How a server processes jobs and what it allows its clients.
pub struct Config<P> {
    pub processor: P,
    pub jobs: Options,
    pub limits: Limits,
    /// With it, requests that are not encrypted are refused.
    pub tls: Option<Tls>,
    pub models: Models,
    pub backups: Option<Backups>,
    /// Where an operator changes access and looks after the backups while the server runs.
    pub access: Option<AccessSocket>,
}

/// Why the server ended early.
#[derive(Debug)]
pub enum ServeError {
    Store(StoreError),
    Network(std::io::Error),
    /// Another copy of the store has taken over.
    Replaced,
}

impl std::error::Error for ServeError {}

impl std::fmt::Display for ServeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(error) => error.fmt(formatter),
            Self::Network(error) => error.fmt(formatter),
            Self::Replaced => BackupError::Replaced.fmt(formatter),
        }
    }
}

pub async fn signal(mut stopped: watch::Receiver<bool>) {
    // An error means the sender is gone, which also means stop.
    let _ = stopped.wait_for(|stop| *stop).await;
}

/// Ends with the server, or soon after a stop. Dropping the runtime closes
/// connections that are still open.
async fn drain(
    server: impl Future<Output = std::io::Result<()>>, stopped: watch::Receiver<bool>,
) -> Result<(), ServeError> {
    let late = async {
        signal(stopped).await;
        sleep(DRAIN_TIMEOUT).await;
    };
    tokio::select! {
        result = server => result.map_err(ServeError::Network),
        () = late => {
            tracing::warn!("closed connections that did not finish in time");
            Ok(())
        }
    }
}

/// Tells everything to stop once `stop` ends, or when the sender is used.
fn stop_with(
    stop: impl Future<Output = ()> + Send + 'static,
) -> (watch::Sender<bool>, watch::Receiver<bool>) {
    let (stopping, stopped) = watch::channel(false);
    let (stop_all, all_stopped) = (stopping.clone(), signal(stopped.clone()));
    tokio::spawn(async move {
        tokio::select! {
            () = stop => { let _ = stopping.send(true); }
            // Or this would wait for good if the server ended by itself.
            () = all_stopped => {}
        }
    });
    (stop_all, stopped)
}

/// Both stop together, so jobs do not wait for slow clients. After an error, the jobs are waited
/// for too: `RocksDB` aborts if a thread still closes the store while the process exits. But a
/// disk that hangs must not keep a server that was replaced from ending.
async fn stop_together<T, E>(
    work: impl Future<Output = Result<T, E>> + Unpin, mut jobs: impl Future<Output = ()> + Unpin,
    after_error: Duration,
) -> Result<T, E> {
    let mut work = work;
    let ended = tokio::select! {
        ended = &mut work => ended,
        () = &mut jobs => return work.await,
    };
    if ended.is_ok() {
        jobs.await;
    } else if timeout(after_error, jobs).await.is_err() {
        tracing::warn!("stopped after an error while jobs still used the store");
    }
    ended
}

/// Waits for a task that ends by itself after a stop.
async fn end(task: Option<JoinHandle<()>>) {
    if let Some(task) = task {
        let _ = task.await;
    }
}

async fn until_stopped(
    listener: TcpListener, app: Router, stopped: watch::Receiver<bool>,
) -> std::io::Result<()> {
    axum::serve(listener, app).with_graceful_shutdown(signal(stopped)).await
}

/// Serves requests, runs background jobs, purges what was erased and keeps `index` up to
/// date until `stop` ends. `metrics_listener` is a separate listener because metrics need no login.
///
/// # Errors
/// Fails if the worker cannot start or the listener breaks.
pub async fn serve<P: Processor>(
    store: Arc<Store>, index: Arc<TextIndex>, config: Config<P>, listener: TcpListener,
    metrics_listener: Option<TcpListener>, stop: impl Future<Output = ()> + Send + 'static,
) -> Result<(), ServeError> {
    let worker = Worker::start(Arc::clone(&store), config.processor, config.jobs);
    let worker = worker.await.map_err(ServeError::Store)?;
    let indexer = Indexer::start(Arc::clone(&index)).map_err(ServeError::Network)?;
    let purger =
        Purger::start(Arc::clone(&store), Arc::clone(&index)).map_err(ServeError::Network)?;
    let (stop_all, stopped) = stop_with(stop);
    let progress = config.backups.as_ref().map(Backups::progress);
    let metrics_server = metrics_listener.map(|listener| {
        let (store, index) = (Arc::clone(&store), Arc::clone(&index));
        let (models, made) = (config.models.clone(), progress.clone());
        let app = metrics::router(store, index, models, worker.counters(), made);
        tokio::spawn(until_stopped(listener, app, stopped.clone()))
    });
    let embeddings = config.models.embeddings.clone();
    let embedding = embeddings.map(|found| tokio::spawn(embedder::run(found, stopped.clone())));
    let access = config
        .access
        .map(|socket| tokio::spawn(socket.run(Arc::clone(&store), progress, stopped.clone())));
    let outside = backups::run(Arc::clone(&store), config.backups, stopped.clone());
    let app = crate::router(store, index, config.models, config.limits);
    let listener = LimitedListener::new(listener, config.limits, config.tls);
    let server =
        axum::serve(listener, app).with_graceful_shutdown(signal(stopped.clone())).into_future();
    let requests = drain(server, stopped.clone());
    let jobs = async {
        signal(stopped.clone()).await;
        tokio::join!(worker.stop(), indexer.stop(), purger.stop(), end(embedding), end(access));
    };
    let work = async {
        let ended = tokio::try_join!(requests, outside);
        // Also after an error, or open connections would go on, and with a replaced server too.
        let _ = stop_all.send(true);
        ended
    };
    let ended = stop_together(Box::pin(work), Box::pin(jobs), AFTER_ERROR).await;
    metrics_server.iter().for_each(JoinHandle::abort);
    ended.map(|_| ())
}

#[cfg(test)]
mod tests {
    use std::future::{pending, ready};

    use super::*;

    const SOON: Duration = Duration::from_millis(50);

    #[tokio::test(start_paused = true)]
    async fn v10b_11_jobs_that_hang_delay_only_an_orderly_end() {
        let end = |work: Result<(), ()>| stop_together(ready(work), Box::pin(pending()), SOON);
        assert_eq!(timeout(2 * SOON, end(Err(()))).await, Ok(Err(())));
        assert!(timeout(2 * SOON, end(Ok(()))).await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn v10b_11_jobs_and_requests_are_both_waited_for() {
        for (work, jobs) in [(1, 2), (2, 1)] {
            let work = Box::pin(async move {
                sleep(work * SOON).await;
                Err::<(), _>(())
            });
            let start = tokio::time::Instant::now();
            let ended = stop_together(work, Box::pin(sleep(jobs * SOON)), 2 * SOON).await;
            assert_eq!((ended, start.elapsed() / 2), (Err(()), SOON));
        }
    }
}

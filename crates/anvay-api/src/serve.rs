use std::sync::Arc;
use std::time::Duration;

use anvay_index::TextIndex;
use anvay_storage::{Store, StoreError};
use anvay_worker::{Options, Processor, Worker};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::time::sleep;

use crate::Limits;
use crate::indexer::Indexer;
use crate::limits::LimitedListener;

/// How long open requests may take to finish once the server is told to stop.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

/// How a server processes jobs and what it allows its clients.
pub struct Config<P> {
    pub processor: P,
    pub jobs: Options,
    pub limits: Limits,
}

/// Why the server ended early.
#[derive(Debug)]
pub enum ServeError {
    Store(StoreError),
    Network(std::io::Error),
}

impl std::error::Error for ServeError {}

impl std::fmt::Display for ServeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(error) => error.fmt(formatter),
            Self::Network(error) => error.fmt(formatter),
        }
    }
}

async fn signal(mut stopped: watch::Receiver<bool>) {
    // An error means the sender is gone, which also means stop.
    let _ = stopped.wait_for(|stop| *stop).await;
}

/// Serves requests, runs background jobs and keeps `index` up to date until `stop` ends. `metrics` is a
/// separate listener because metrics need no login.
///
/// # Errors
/// Fails if the worker cannot start or the listener breaks.
pub async fn serve<P: Processor>(
    store: Arc<Store>, index: Arc<TextIndex>, config: Config<P>, listener: TcpListener,
    metrics: Option<TcpListener>, stop: impl Future<Output = ()> + Send + 'static,
) -> Result<(), ServeError> {
    let worker = Worker::start(Arc::clone(&store), config.processor, config.jobs);
    let worker = worker.await.map_err(ServeError::Store)?;
    let indexer = Indexer::start(Arc::clone(&index)).map_err(ServeError::Network)?;
    let (stopping, stopped) = watch::channel(false);
    let metrics = metrics.map(|listener| {
        let app = crate::metrics::router(Arc::clone(&store), Arc::clone(&index), worker.counters());
        let server = axum::serve(listener, app).with_graceful_shutdown(signal(stopped.clone()));
        tokio::spawn(server.into_future())
    });
    tokio::spawn(async move {
        stop.await;
        let _ = stopping.send(true);
    });
    let app = crate::router(store, index, config.limits);
    let server = axum::serve(LimitedListener::new(listener, config.limits), app)
        .with_graceful_shutdown(signal(stopped.clone()));
    let requests = async {
        // Dropping the runtime closes connections that are still open, but waits
        // for storage calls that have started.
        tokio::select! {
            result = server => result.map_err(ServeError::Network),
            () = async { signal(stopped.clone()).await; sleep(DRAIN_TIMEOUT).await } => {
                tracing::warn!("closed connections that did not finish in time");
                Ok(())
            }
        }
    };
    let jobs = async {
        signal(stopped.clone()).await;
        tokio::join!(worker.stop(), indexer.stop());
    };
    // Both stop together, so jobs do not wait for slow clients. A broken
    // listener ends the server at once; its jobs' leases then expire.
    tokio::try_join!(requests, async {
        jobs.await;
        Ok(())
    })?;
    if let Some(metrics) = metrics {
        metrics.abort();
    }
    Ok(())
}

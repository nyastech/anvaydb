use std::sync::Arc;
use std::time::Duration;

use anvay_storage::{Store, StoreError};
use anvay_worker::{Options, Processor, Worker};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::time::sleep;

/// How long open requests may take to finish once the server is told to stop.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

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

/// Serves requests and runs background jobs until `stop` ends. `metrics` is a
/// separate listener because metrics need no login.
///
/// # Errors
/// Fails if the worker cannot start or the listener breaks.
pub async fn serve<P: Processor>(
    store: Arc<Store>, processor: P, options: Options, listener: TcpListener,
    metrics: Option<TcpListener>, stop: impl Future<Output = ()> + Send + 'static,
) -> Result<(), ServeError> {
    let worker = Worker::start(Arc::clone(&store), processor, options);
    let worker = worker.await.map_err(ServeError::Store)?;
    let (stopping, stopped) = watch::channel(false);
    let signal = |mut stopped: watch::Receiver<bool>| async move {
        // An error means the sender is gone, which also means stop.
        let _ = stopped.wait_for(|stop| *stop).await;
    };
    let metrics = metrics.map(|listener| {
        let app = crate::metrics::router(Arc::clone(&store), worker.counters());
        let server = axum::serve(listener, app).with_graceful_shutdown(signal(stopped.clone()));
        tokio::spawn(server.into_future())
    });
    tokio::spawn(async move {
        stop.await;
        let _ = stopping.send(true);
    });
    let server =
        axum::serve(listener, crate::router(store)).with_graceful_shutdown(signal(stopped.clone()));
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
        worker.stop().await;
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

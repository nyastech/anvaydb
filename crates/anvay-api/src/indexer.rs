use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::Duration;
use std::{io, thread};

use anvay_index::{IndexError, Progress, TextIndex};
use tokio::sync::oneshot;
use tokio::time::timeout;

/// Waiting groups new changes, so they need fewer index commits. Each commit
/// competes with captures for the disk.
const IDLE: Duration = Duration::from_millis(500);
/// Between commits while changes are known to wait, so captures get their turn at the
/// disk.
const BUSY: Duration = Duration::from_millis(20);
/// Doubled for every further failure, since a failed rebuild is costly.
const AFTER_FAILURE: Duration = Duration::from_secs(5);
const LONGEST: Duration = Duration::from_secs(60);
/// A large commit can take longer. It is then abandoned, as in a crash.
const GRACE: Duration = Duration::from_secs(5);

/// The one thread that applies changes to the text index.
pub struct Indexer {
    index: Arc<TextIndex>,
    stop: Sender<()>,
    ended: oneshot::Receiver<()>,
}

impl Indexer {
    pub fn start(index: Arc<TextIndex>) -> io::Result<Self> {
        let (stop, stopped) = mpsc::channel();
        let (ending, ended) = oneshot::channel();
        let shared = Arc::clone(&index);
        // Not a runtime task, since the runtime would wait for a long rebuild.
        thread::Builder::new().name("text-index".into()).spawn(move || {
            let (mut wait, mut after_failure) = (Duration::ZERO, AFTER_FAILURE);
            // A dropped sender also means stop.
            while stopped.recv_timeout(wait) == Err(RecvTimeoutError::Timeout) {
                // A panic must not end indexing while the server goes on.
                let result = catch_unwind(AssertUnwindSafe(|| index.step()));
                let succeeded = matches!(result, Ok(Ok(_)));
                wait = match result.unwrap_or(Err(IndexError::Damaged("indexing panicked"))) {
                    Ok(Progress::Idle | Progress::Applied) => IDLE,
                    Ok(Progress::Behind) => BUSY,
                    Ok(Progress::Rebuilt) => {
                        tracing::info!("the text index was built");
                        BUSY
                    }
                    Err(IndexError::Stopped) => Duration::ZERO,
                    Err(error) => {
                        tracing::error!(%error, "the text index could not be updated");
                        let wait = after_failure;
                        after_failure = (2 * after_failure).min(LONGEST);
                        wait
                    }
                };
                if succeeded {
                    after_failure = AFTER_FAILURE;
                }
            }
            drop(index);
            let _ = ending.send(());
        })?;
        Ok(Self { index: shared, stop, ended })
    }

    /// Lets the present step finish, if it does so soon.
    pub async fn stop(self) {
        let _ = self.stop.send(());
        self.index.stop();
        // The store closes once nothing refers to it.
        drop(self.index);
        if timeout(GRACE, self.ended).await.is_err() {
            tracing::warn!("stopped while the text index was still being updated");
        }
    }
}

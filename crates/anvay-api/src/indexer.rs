use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::Duration;
use std::{io, thread};

use anvay_index::{Progress, TextIndex};
use tokio::sync::oneshot;
use tokio::time::timeout;

/// Waiting groups new changes, so they need fewer index commits.
const IDLE: Duration = Duration::from_millis(500);
/// Between commits while there is more to do, so captures get their turn at the
/// disk.
const BUSY: Duration = Duration::from_millis(20);
const AFTER_FAILURE: Duration = Duration::from_secs(5);
/// A rebuild can take far longer. It is then abandoned, as in a crash.
const GRACE: Duration = Duration::from_secs(5);

/// The one thread that applies changes to the text index.
pub struct Indexer {
    stop: Sender<()>,
    ended: oneshot::Receiver<()>,
}

impl Indexer {
    pub fn start(index: Arc<TextIndex>) -> io::Result<Self> {
        let (stop, stopped) = mpsc::channel();
        let (ending, ended) = oneshot::channel();
        // Not a runtime task, since the runtime would wait for a long rebuild.
        thread::Builder::new().name("text-index".into()).spawn(move || {
            let mut wait = Duration::ZERO;
            // A dropped sender also means stop.
            while stopped.recv_timeout(wait) == Err(RecvTimeoutError::Timeout) {
                wait = match index.step() {
                    Ok(Progress::Idle) => IDLE,
                    Ok(Progress::Applied) => BUSY,
                    Ok(Progress::Rebuilt) => {
                        tracing::info!("the text index was built");
                        BUSY
                    }
                    Err(error) => {
                        tracing::error!(%error, "the text index could not be updated");
                        AFTER_FAILURE
                    }
                };
            }
            drop(index);
            let _ = ending.send(());
        })?;
        Ok(Self { stop, ended })
    }

    /// Lets the present step finish, if it does so soon.
    pub async fn stop(self) {
        let _ = self.stop.send(());
        if timeout(GRACE, self.ended).await.is_err() {
            tracing::warn!("stopped while the text index was still being updated");
        }
    }
}

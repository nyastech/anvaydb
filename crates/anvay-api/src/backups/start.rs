//! What a server finds out before it serves: whether another copy of its store has taken over.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anvay_backup::{BackupError, Publisher};
use anvay_storage::Store;
use tokio::sync::watch;
use tokio::time::{sleep, timeout};

use super::progress::{Part, WAITS};
use super::{AFTER_FAILURE, ANSWER, Backups, patiently};
use crate::access::AccessSocket;

/// How long a start waits for the place of the mark.
const START: Duration = Duration::from_secs(10);
/// The longest wait between two tries of a server that may not serve yet.
const SOON: Duration = Duration::from_secs(5);

impl Backups {
    /// Whether the server may serve. If it is to wait until that is certain, it can be told to stop
    /// before.
    ///
    /// # Errors
    /// Fails if another copy of the store has taken over.
    pub async fn may_serve(
        &mut self, wait: bool, store: &Arc<Store>, data_dir: &Path, stop: impl Future<Output = ()>,
    ) -> Result<bool, BackupError> {
        if wait {
            return self.wait_for_mark(store, data_dir, stop).await;
        }
        self.check().await.map(|()| true)
    }

    /// Checks at a start that no other copy of the store has taken over. If the place of the
    /// mark cannot be reached, the server may start all the same.
    async fn check(&mut self) -> Result<(), BackupError> {
        match timeout(START, self.publisher.check()).await {
            Ok(Ok(())) => self.progress.works(Part::Mark),
            Ok(Err(BackupError::Replaced)) => return Err(BackupError::Replaced),
            Ok(Err(error)) => {
                tracing::error!(%error, "it is not known whether another copy of this store runs");
                self.progress.fails(Part::Mark, error.to_string());
            }
            Err(_) => {
                let late = "the place for the mark did not answer in time";
                tracing::error!("{late}");
                self.progress.fails(Part::Mark, late.to_owned());
            }
        }
        Ok(())
    }

    /// Like [`Self::check`], but tries until it is certain. Meanwhile commands can ask for the state,
    /// and nothing else. Returns `false` if the server is to stop.
    async fn wait_for_mark(
        &mut self, store: &Arc<Store>, data_dir: &Path, stop: impl Future<Output = ()>,
    ) -> Result<bool, BackupError> {
        self.progress.set_waits(true);
        let (end, ended) = watch::channel(false);
        let socket = AccessSocket::open(data_dir).map(|socket| {
            tokio::spawn(socket.run(Arc::clone(store), Some(self.progress.clone()), ended))
        });
        let known = tokio::select! {
            () = stop => Ok(false),
            known = self.until_known() => known.map(|()| true),
        };
        let _ = end.send(true);
        if let Some(socket) = socket {
            // The server has one of its own next, at the same path.
            let _ = socket.await;
        }
        self.progress.set_waits(false);
        known
    }

    async fn until_known(&mut self) -> Result<(), BackupError> {
        let mut wait = AFTER_FAILURE;
        loop {
            match patiently(check(&mut self.publisher), ANSWER, &self.progress).await {
                Ok(()) => {
                    self.progress.works(Part::Mark);
                    return Ok(());
                }
                Err(BackupError::Replaced) => return Err(BackupError::Replaced),
                Err(error) => {
                    tracing::error!(%error, "{WAITS}");
                    self.progress.fails(Part::Mark, error.to_string());
                }
            }
            sleep(wait).await;
            wait = (2 * wait).min(SOON);
        }
    }
}

async fn check(publisher: &mut Publisher) -> Result<(), BackupError> {
    publisher.check().await
}

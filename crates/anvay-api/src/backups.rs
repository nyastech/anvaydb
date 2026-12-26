//! Stores the ledger outside the store all the time, and makes a checkpoint now and then.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use anvay_backup::{BackupError, Kept, Places, Publisher, back_up, newest_made_at};
use anvay_core::Timestamp;
use anvay_storage::Store;
use anvay_worker::now;
use tokio::sync::watch;
use tokio::time::{Instant, sleep, timeout};

use crate::ServeError;
use crate::serve::signal;

const IDLE: Duration = Duration::from_millis(200);
/// Doubled for every further failure.
const AFTER_FAILURE: Duration = Duration::from_secs(1);
const LONGEST: Duration = Duration::from_secs(60);
/// How often to look whether another copy of the store has taken over.
const CHECK: Duration = Duration::from_secs(30);
/// How long a start waits for the place of the mark.
const START: Duration = Duration::from_secs(10);
/// How long a checkpoint waits for the ledger, before it is given up.
const COVER: Duration = Duration::from_secs(600);
const CHECKPOINT_AFTER_FAILURE: Duration = Duration::from_secs(300);

/// When the newest checkpoint was made, or 0.
#[derive(Clone, Default)]
pub struct Made(Arc<AtomicI64>);

impl Made {
    fn set(&self, at: Timestamp) {
        self.0.store(at.as_micros(), Ordering::Relaxed);
    }

    pub fn newest(&self) -> Option<Timestamp> {
        let at = self.0.load(Ordering::Relaxed);
        (at != 0).then(|| Timestamp::from_micros(at))
    }
}

/// What a server stores outside, and how often it makes checkpoints.
pub struct Backups {
    pub publisher: Publisher,
    pub places: Arc<Places>,
    pub interval: Duration,
    pub keep: usize,
    made: Made,
}

impl Backups {
    #[must_use]
    pub fn new(publisher: Publisher, places: Arc<Places>, interval: Duration, keep: usize) -> Self {
        Self { publisher, places, interval, keep, made: Made::default() }
    }

    pub(crate) fn made(&self) -> Made {
        self.made.clone()
    }
}

/// Checks at a start that no other copy of the store has taken over. If the place of the
/// mark cannot be reached, the server may start all the same.
///
/// # Errors
/// Fails if another has.
pub async fn check_ledger(publisher: &mut Publisher) -> Result<(), BackupError> {
    match timeout(START, publisher.check()).await {
        Ok(Ok(())) => {}
        Ok(Err(BackupError::Replaced)) => return Err(BackupError::Replaced),
        Ok(Err(error)) => {
            tracing::error!(%error, "it is not known whether another copy of this store runs");
        }
        Err(_) => tracing::error!("the place for the mark did not answer in time"),
    }
    Ok(())
}

/// Makes one checkpoint for a store that no server uses.
///
/// # Errors
/// Fails if a place cannot be used, or another copy of the store has taken over.
pub async fn try_back_up(
    store: &Arc<Store>, places: &Arc<Places>, keep: usize,
) -> Result<Kept, BackupError> {
    let mut publisher = Publisher::new(Arc::clone(store), Arc::clone(places));
    publisher.publish().await?;
    back_up(store, places, keep, now(), async |_| publisher.publish().await).await
}

/// Runs until the server stops, or until another copy of the store has taken over.
pub async fn run(
    store: Arc<Store>, backups: Option<Backups>, stopped: watch::Receiver<bool>,
) -> Result<(), ServeError> {
    let Some(Backups { publisher, places, interval, keep, made }) = backups else {
        return Ok(());
    };
    let checkpoints = async {
        if places.has_backup() {
            make_checkpoints(&store, &places, interval, keep, &made).await;
        }
        std::future::pending::<()>().await;
    };
    tokio::select! {
        // Both can be cut off at any moment, like by a crash.
        () = signal(stopped) => Ok(()),
        () = publish(publisher) => Err(ServeError::Replaced),
        () = checkpoints => Ok(()),
    }
}

/// Ends only once another copy of the store has taken over.
async fn publish(mut publisher: Publisher) {
    let (mut wait, mut after_failure) = (IDLE, AFTER_FAILURE);
    let mut checked = Instant::now();
    loop {
        sleep(wait).await;
        let mut done = publisher.publish().await;
        if done.is_ok() && checked.elapsed() >= CHECK {
            done = publisher.check().await;
            checked = Instant::now();
        }
        match done {
            Ok(()) => (wait, after_failure) = (IDLE, AFTER_FAILURE),
            Err(BackupError::Replaced) => return,
            Err(error) => {
                tracing::error!(%error, "changes could not be stored outside this server");
                wait = after_failure;
                after_failure = (2 * after_failure).min(LONGEST);
            }
        }
    }
}

async fn make_checkpoints(
    store: &Arc<Store>, places: &Places, interval: Duration, keep: usize, made: &Made,
) {
    loop {
        match make_next(store, places, interval, keep, made).await {
            Ok(Kept { id, bytes }) => tracing::info!(%id, bytes, "made a checkpoint"),
            Err(error) => {
                tracing::error!(%error, "a checkpoint could not be made");
                sleep(CHECKPOINT_AFTER_FAILURE.min(interval)).await;
            }
        }
    }
}

/// Waits until the next checkpoint is due, and makes it.
async fn make_next(
    store: &Arc<Store>, places: &Places, interval: Duration, keep: usize, made: &Made,
) -> Result<Kept, BackupError> {
    if let Some(newest) = newest_made_at(places, store.store_id()).await? {
        made.set(newest);
        let age = now().as_micros().saturating_sub(newest.as_micros());
        let age = Duration::from_micros(u64::try_from(age).unwrap_or(0));
        sleep(interval.saturating_sub(age)).await;
    }
    let at = now();
    let kept = back_up(store, places, keep, at, async |sequence| covered(store, sequence).await);
    let kept = kept.await?;
    made.set(at);
    Ok(kept)
}

/// Waits until the ledger is stored outside up to this number.
async fn covered(store: &Arc<Store>, sequence: u64) -> Result<(), BackupError> {
    let end = Instant::now() + COVER;
    while store.is_pending(sequence)? {
        if Instant::now() > end {
            let late = "the ledger was not stored outside in time for the checkpoint";
            return Err(BackupError::NoCheckpoint(late.to_owned()));
        }
        sleep(IDLE).await;
    }
    Ok(())
}

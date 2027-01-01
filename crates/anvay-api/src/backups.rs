//! Stores the ledger outside the store all the time, and makes a checkpoint now and then.

mod progress;
mod start;

use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use anvay_backup::{
    BackupError, Cover, Kept, Places, Publisher, Watch, back_up, covers, newest_made_at,
};
use anvay_storage::{Store, StoreError};
use anvay_worker::now;
use tokio::sync::watch;
use tokio::task::spawn_blocking;
use tokio::time::{Instant, sleep, timeout};

use self::progress::Part;
pub use self::progress::{Asked, BackupCommand, Progress, Request, WAITS};
use crate::ServeError;
use crate::serve::signal;

const IDLE: Duration = Duration::from_millis(200);
/// Doubled for every further failure.
const AFTER_FAILURE: Duration = Duration::from_secs(1);
const LONGEST: Duration = Duration::from_secs(30);
/// How often to look whether another copy of the store has taken over.
const CHECK: Duration = Duration::from_secs(30);
/// How long that may take before the log says so.
const ANSWER: Duration = Duration::from_secs(30);
/// How long a checkpoint waits for the ledger, before it is given up.
const COVER: Duration = Duration::from_secs(600);
const CHECKPOINT_AFTER_FAILURE: Duration = Duration::from_secs(300);

/// What a server stores outside, and how often it makes checkpoints.
pub struct Backups {
    pub publisher: Publisher,
    pub places: Arc<Places>,
    pub interval: Duration,
    pub keep: usize,
    progress: Progress,
}

impl Backups {
    /// Nothing is asked of the places yet.
    #[must_use]
    pub fn new(publisher: Publisher, places: Arc<Places>, interval: Duration, keep: usize) -> Self {
        let progress = Progress::new(places.has_backup());
        Self { publisher, places, interval, keep, progress }
    }

    pub(crate) fn progress(&self) -> Progress {
        self.progress.clone()
    }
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
    back_up(store, places, keep, now(), &mut publisher).await
}

/// Runs until the server stops, or until another copy of the store has taken over.
pub async fn run(
    store: Arc<Store>, backups: Option<Backups>, stopped: watch::Receiver<bool>,
) -> Result<(), ServeError> {
    let Some(Backups { publisher, places, interval, keep, progress }) = backups else {
        return Ok(());
    };
    let watched = Watch::new(Arc::clone(&store), Arc::clone(&places));
    let checkpoints = async {
        if places.has_backup() {
            let mut ledger = Ledger { store: Arc::clone(&store), places: Arc::clone(&places) };
            make_checkpoints(&mut ledger, &places, interval, keep, &progress).await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        // Both can be cut off at any moment, like by a crash.
        () = signal(stopped) => Ok(()),
        () = publish(publisher, &progress) => Err(ServeError::Replaced),
        () = watch(watched, &progress) => Err(ServeError::Replaced),
        () = checkpoints => Err(ServeError::Replaced),
    }
}

/// Ends only once another copy of the store has taken over. Only the mark tells it, so this
/// goes on while the ledger cannot be reached or takes long.
async fn watch(mut watch: Watch, progress: &Progress) {
    loop {
        sleep(CHECK).await;
        match patiently(watch.check(), ANSWER, progress).await {
            Ok(()) => progress.works(Part::Mark),
            Err(BackupError::Replaced) => return,
            // With nothing to store, nothing else would tell it.
            Err(error) => {
                tracing::error!(%error, "it is not known if this server is replaced");
                progress.fails(Part::Mark, error.to_string());
            }
        }
    }
}

/// Waits for a look at the marks, and says so now and then. It is not begun anew, since it could
/// then never end if each of its many steps is slow. Each step has a limit of its own.
async fn patiently<T>(look: impl Future<Output = T>, each: Duration, progress: &Progress) -> T {
    let mut look = pin!(look);
    loop {
        if let Ok(found) = timeout(each, &mut look).await {
            return found;
        }
        let slow = "the place for the mark is slow; it is not known if this server is replaced";
        tracing::error!("{slow}");
        progress.fails(Part::Mark, slow.to_owned());
    }
}

/// Ends only once another copy of the store has taken over. It may take as long as it needs
/// to store a whole ledger again. Each step of that has a limit of its own.
async fn publish(mut publisher: Publisher, progress: &Progress) {
    let (mut wait, mut after_failure) = (IDLE, AFTER_FAILURE);
    loop {
        sleep(wait).await;
        match publisher.publish().await {
            Ok(()) => {
                (wait, after_failure) = (IDLE, AFTER_FAILURE);
                progress.works(Part::Ledger);
            }
            Err(BackupError::Replaced) => return,
            Err(error) => {
                tracing::error!(%error, "changes could not be stored outside this server");
                progress.fails(Part::Ledger, error.to_string());
                wait = after_failure;
                after_failure = (2 * after_failure).min(LONGEST);
            }
        }
    }
}

/// What checkpoints have to wait for.
struct Ledger {
    store: Arc<Store>,
    places: Arc<Places>,
}

/// Ends only once another copy of the store has taken over.
async fn make_checkpoints(
    ledger: &mut Ledger, places: &Places, interval: Duration, keep: usize, progress: &Progress,
) {
    loop {
        match make_next(ledger, places, interval, keep, progress).await {
            Ok(Kept { id, bytes, not_deleted }) => {
                tracing::info!(%id, bytes, "made a checkpoint");
                if let Some(error) = not_deleted {
                    tracing::error!(error, "older checkpoints could not be deleted");
                }
            }
            // The others may not find out, if the mark cannot be reached from now on.
            Err(BackupError::Replaced) => return,
            Err(error) => {
                tracing::error!(%error, "a checkpoint could not be made");
                progress.failed(error.to_string());
                // Not if somebody asks, who has most likely mended what was wrong.
                let _ = timeout(CHECKPOINT_AFTER_FAILURE.min(interval), progress.asked()).await;
            }
        }
    }
}

/// Waits until the next checkpoint is due or somebody asks for one, and makes it.
async fn make_next(
    ledger: &mut Ledger, places: &Places, interval: Duration, keep: usize, progress: &Progress,
) -> Result<Kept, BackupError> {
    // Before all that can fail, so that whoever has asked is told of it.
    progress.take();
    let newest = newest_made_at(&ledger.store, places).await?;
    // Also if there is none any more, or its age would be told although it is gone.
    progress.set_newest(newest);
    if let Some(newest) = newest {
        let age = now().as_micros().saturating_sub(newest.as_micros());
        let age = Duration::from_micros(u64::try_from(age).unwrap_or(0));
        let _ = timeout(interval.saturating_sub(age), progress.asked()).await;
    }
    let at = now();
    progress.begins(at);
    let store = Arc::clone(&ledger.store);
    let kept = back_up(&store, places, keep, at, ledger).await?;
    progress.made(at, kept.clone());
    Ok(kept)
}

impl Ledger {
    /// An outage of the mark means that it is not known yet. It can end soon, and giving up
    /// at once would throw away a copy that took hours.
    async fn is_covered(&self, sequence: u64) -> Result<bool, BackupError> {
        match covers(&self.store, &self.places, sequence).await {
            Err(BackupError::Replaced) => Err(BackupError::Replaced),
            Err(error) => {
                tracing::warn!(%error, "a checkpoint waits for the mark");
                Ok(false)
            }
            known => known,
        }
    }

    async fn is_pending(&self, sequence: u64) -> Result<bool, BackupError> {
        let store = Arc::clone(&self.store);
        let pending = spawn_blocking(move || store.is_pending(sequence)).await;
        Ok(pending
            .map_err(|_| StoreError::Inconsistent("a call of the store did not finish"))??)
    }
}

impl Cover for Ledger {
    /// Waits until it is stored outside up to this number. Then looks again whether this copy
    /// of the store is the one that goes on: another one would push out good checkpoints.
    async fn cover(&mut self, sequence: u64) -> Result<(), BackupError> {
        let end = Instant::now() + COVER;
        let mut wait = IDLE;
        while self.is_pending(sequence).await? || !self.is_covered(sequence).await? {
            if Instant::now() > end {
                let late = "the ledger or the mark could not be reached in time for the checkpoint";
                return Err(BackupError::NoCheckpoint(late.to_owned()));
            }
            sleep(wait).await;
            // Hardly any wait is long, except in an outage.
            wait = (2 * wait).min(LONGEST);
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use anvay_backup::{Keys, Urls, Wanted, restore};
    use anvay_index::TextIndex;
    use anvay_storage::Options;
    use anvay_worker::Fingerprinter;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;
    use crate::{Config, Limits, Models, serve};

    #[tokio::test]
    async fn v10b_11_a_slow_look_at_the_marks_is_not_begun_again() {
        let begun = AtomicUsize::new(0);
        let look = async {
            begun.fetch_add(1, Ordering::Relaxed);
            for _ in 0..5 {
                sleep(Duration::from_millis(20)).await;
            }
        };
        let progress = Progress::new(true);
        timeout(CHECK, patiently(look, Duration::from_millis(30), &progress)).await.unwrap();
        assert_eq!(begun.into_inner(), 1);
        // Whoever asks meanwhile is told why it takes so long.
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), Options::default()).unwrap();
        let state = progress.run(&store, BackupCommand::State).unwrap();
        assert!(state["failures"]["mark"]["why"].as_str().unwrap().contains("slow"), "{state}");
    }

    fn config(backups: Backups) -> Config<Fingerprinter> {
        Config {
            processor: Fingerprinter,
            jobs: anvay_worker::Options::default(),
            limits: Limits::default(),
            models: Models::default(),
            tls: None,
            backups: Some(backups),
            access: None,
        }
    }

    fn places(disks: &Path) -> Arc<Places> {
        let url = |name| {
            let folder = disks.join(name);
            std::fs::create_dir(&folder).unwrap();
            Some((format!("file://{}", folder.display()), Keys::default()))
        };
        let urls = Urls { backup: url("checkpoints"), ledger: url("ledger"), mark: url("mark") };
        Arc::new(Places::new(urls, &disks.join("data")).unwrap().unwrap())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn v10b_11_a_replaced_server_has_closed_its_store_when_it_ends() {
        let disks = tempfile::tempdir().unwrap();
        let at = |name: &str| disks.path().join(name);
        let places = places(disks.path());
        let store = Arc::new(Store::open(&at("data"), Options::default()).unwrap());
        let mut publisher = Publisher::new(Arc::clone(&store), Arc::clone(&places));
        back_up(&store, &places, 7, now(), &mut publisher).await.unwrap();
        restore(&places, &at("new"), Wanted::default()).await.unwrap();
        let config = config(Backups::new(publisher, places, Duration::ZERO, 7));
        let index = Arc::new(TextIndex::open(Arc::clone(&store), &at("data")));
        let is_open = Arc::downgrade(&store);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let served = serve(store, index, config, listener, None, std::future::pending());
        let ended = timeout(CHECK, served).await.unwrap();
        assert!(matches!(ended, Err(ServeError::Replaced)));
        // A thread that still had it could close it while the process exits.
        assert_eq!(is_open.strong_count(), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn v10b_11_a_server_also_stops_if_a_checkpoint_finds_it_was_replaced() {
        let disks = tempfile::tempdir().unwrap();
        let at = |name: &str| disks.path().join(name);
        let places = places(disks.path());
        let store = Arc::new(Store::open(&at("data"), Options::default()).unwrap());
        // It has nothing to store, so it does not look at the mark for that.
        let mut publisher = Publisher::new(Arc::clone(&store), Arc::clone(&places));
        back_up(&store, &places, 7, now(), &mut publisher).await.unwrap();
        restore(&places, &at("new"), Wanted::default()).await.unwrap();
        let backups = Backups::new(publisher, places, Duration::ZERO, 7);
        // Its only checkpoint is gone by now.
        let progress = backups.progress();
        progress.set_newest(Some(now()));
        std::fs::remove_dir_all(at("checkpoints").join(store.store_id().to_string())).unwrap();
        let index = Arc::new(TextIndex::open(Arc::clone(&store), &at("data")));
        let config = config(backups);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let metrics = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let metrics_at = metrics.local_addr().unwrap();
        // A client that keeps its connection open. It is in the queue before the server starts.
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        client.write_all(b"GET /v1/admin/ready HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
        let held = Arc::new(());
        let is_held = Arc::downgrade(&held);
        let never = async move {
            std::future::pending::<()>().await;
            drop(held);
        };
        let served = serve(store, index, config, listener, Some(metrics), never);
        // Before it looks for this alone.
        let ended = timeout(CHECK / 2, served).await.unwrap();
        assert!(matches!(ended, Err(ServeError::Replaced)));
        assert_eq!(progress.newest(), None);
        // Nothing goes on after that, although this runtime does.
        let mut said = Vec::new();
        let closed = timeout(Duration::from_secs(5), client.read_to_end(&mut said)).await;
        assert!(closed.is_ok(), "{}", String::from_utf8_lossy(&said));
        let end = Instant::now() + Duration::from_secs(5);
        while TcpStream::connect(metrics_at).await.is_ok() || is_held.strong_count() > 0 {
            assert!(Instant::now() < end);
            sleep(Duration::from_millis(20)).await;
        }
    }
}

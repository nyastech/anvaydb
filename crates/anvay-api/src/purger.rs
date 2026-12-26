use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};
use std::{io, thread};

use anvay_index::TextIndex;
use anvay_storage::{ErasureState, Store, Unfinished};
use anvay_worker::now;
use tokio::sync::oneshot;
use tokio::time::timeout;

const IDLE: Duration = Duration::from_millis(200);
/// Doubled for every further failure.
const AFTER_FAILURE: Duration = Duration::from_secs(5);
const LONGEST: Duration = Duration::from_secs(60);
/// Between the steps of a purge. It must not hold up a stop for long.
const LONGEST_PAUSE: Duration = Duration::from_millis(500);
/// After rewriting files, the disk rests for this many times as long.
const REST: u32 = 9;
/// Rewriting a file can take longer. It is then abandoned, as in a crash.
const GRACE: Duration = Duration::from_secs(5);

/// The one thread that purges what was erased.
pub struct Purger {
    stopping: Arc<AtomicBool>,
    stop: Sender<()>,
    ended: oneshot::Receiver<()>,
}

struct Work {
    store: Arc<Store>,
    index: Arc<TextIndex>,
    stopping: Arc<AtomicBool>,
    /// When files may be rewritten again.
    next_rewrite: Instant,
}

impl Work {
    /// Purges every erasure as far as possible. Returns whether all went well. One that
    /// fails does not hold up the others.
    fn round(&mut self) -> bool {
        let mut well = true;
        let Some(unfinished) = self.unfinished() else { return false };
        for Unfinished { tenant, id, .. } in unfinished {
            loop {
                if self.stopping.load(Ordering::Relaxed) {
                    return true;
                }
                let start = Instant::now();
                let step = self.store.purge_step(tenant, id);
                // So that captures wait for the disk at most half of the time.
                thread::sleep(start.elapsed().min(LONGEST_PAUSE));
                match step {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(error) => {
                        tracing::error!(%id, %error, "an erasure could not be purged");
                        well = false;
                        break;
                    }
                }
            }
        }
        well & self.rewrite()
    }

    fn unfinished(&self) -> Option<Vec<Unfinished>> {
        let logged = |error| tracing::error!(%error, "the erasures could not be read");
        self.store.unfinished_erasures().map_err(logged).ok()
    }

    /// Rewrites the files for all that is purged, once the text index has followed.
    fn rewrite(&mut self) -> bool {
        if Instant::now() < self.next_rewrite {
            return true;
        }
        let Some(mut ready) = self.unfinished() else { return false };
        ready.retain(|Unfinished { tenant, erasure, .. }| {
            matches!(erasure.state, ErasureState::Purged { last_change }
                if self.index.position(*tenant).is_some_and(|position| position >= last_change))
        });
        if ready.is_empty() {
            return true;
        }
        let start = Instant::now();
        let index = self.index.rewrite().map_err(|error| {
            tracing::error!(%error, "erased text could not be removed from the index");
        });
        let indexed = start.elapsed();
        let done = index.and_then(|index| {
            let failed = |error| tracing::error!(%error, "erased data could not be removed");
            let files = index && self.store.rewrite_files(&ready).map_err(failed)?;
            if files { self.store.complete_erasures(&ready, now).map_err(failed) } else { Ok(()) }
        });
        let (erasures, index, all) =
            (ready.len(), indexed.as_millis(), start.elapsed().as_millis());
        tracing::info!(erasures, index_ms = index, all_ms = all, "rewrote files with erased data");
        self.next_rewrite = Instant::now() + start.elapsed() * REST;
        done.is_ok()
    }
}

impl Purger {
    pub fn start(store: Arc<Store>, index: Arc<TextIndex>) -> io::Result<Self> {
        let (stop, stopped) = mpsc::channel();
        let (ending, ended) = oneshot::channel();
        let stopping = Arc::new(AtomicBool::new(false));
        let next_rewrite = Instant::now();
        let mut work = Work { store, index, stopping: Arc::clone(&stopping), next_rewrite };
        // Not a runtime task, since the runtime would wait for it.
        thread::Builder::new().name("purger".into()).spawn(move || {
            let (mut wait, mut after_failure) = (IDLE, AFTER_FAILURE);
            // A dropped sender also means stop.
            while stopped.recv_timeout(wait) == Err(RecvTimeoutError::Timeout) {
                // A panic must not end purging while the server goes on.
                if catch_unwind(AssertUnwindSafe(|| work.round())).unwrap_or(false) {
                    (wait, after_failure) = (IDLE, AFTER_FAILURE);
                } else {
                    wait = after_failure;
                    after_failure = (2 * after_failure).min(LONGEST);
                }
            }
            drop(work);
            let _ = ending.send(());
        })?;
        Ok(Self { stopping, stop, ended })
    }

    /// Lets the present step finish, if it does so soon.
    pub async fn stop(self) {
        self.stopping.store(true, Ordering::Relaxed);
        let _ = self.stop.send(());
        if timeout(GRACE, self.ended).await.is_err() {
            tracing::warn!("stopped while erased data was still being removed from files");
        }
    }
}

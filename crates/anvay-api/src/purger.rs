use std::collections::{HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};
use std::{io, thread};

use anvay_index::{IndexError, TextIndex};
use anvay_storage::{ErasureState, Replaced, Store, StoreError, Unfinished};
use anvay_worker::now;
use tokio::sync::oneshot;
use tokio::time::timeout;
use uuid::Uuid;

const IDLE: Duration = Duration::from_millis(200);
/// Doubled for every further failure.
const AFTER_FAILURE: Duration = Duration::from_secs(5);
const LONGEST: Duration = Duration::from_secs(60);
/// Between the steps of a purge. It must not hold up a stop for long.
const LONGEST_PAUSE: Duration = Duration::from_millis(500);
/// After rewriting files, the disk rests for this many times as long.
const REST: u32 = 9;
/// Between looks at whether replaced files are deleted.
const UNTIL_DELETED: Duration = Duration::from_secs(5);
/// Rewriting a file can take longer. It is then abandoned, as in a crash.
const GRACE: Duration = Duration::from_secs(5);

/// The one thread that purges what was erased.
pub struct Purger {
    stopping: Arc<AtomicBool>,
    stop: Sender<()>,
    ended: oneshot::Receiver<()>,
}

/// When to try again what has failed.
struct Later {
    at: Instant,
    /// After the next failure.
    wait: Duration,
}

impl Later {
    fn after(earlier: Option<&Self>) -> Self {
        let wait = earlier.map_or(AFTER_FAILURE, |earlier| earlier.wait);
        Self { at: Instant::now() + wait, wait: (2 * wait).min(LONGEST) }
    }
}

struct Work {
    store: Arc<Store>,
    index: Arc<TextIndex>,
    stopping: Arc<AtomicBool>,
    /// Erasures that failed. The others do not wait for them.
    failed: HashMap<Uuid, Later>,
    /// Those that are known to be damaged, so that each is logged once.
    damaged: HashSet<Uuid>,
    /// When files may be rewritten again.
    next_rewrite: Instant,
    rewrite_failed: Option<Later>,
    /// What completes once the files from before are deleted, and when to look again.
    rewritten: Option<(Vec<Unfinished>, Replaced, Instant)>,
}

impl Work {
    fn new(store: Arc<Store>, index: Arc<TextIndex>, stopping: Arc<AtomicBool>) -> Self {
        let (failed, damaged) = (HashMap::new(), HashSet::new());
        let next_rewrite = Instant::now();
        let (rewrite_failed, rewritten) = (None, None);
        Self { store, index, stopping, failed, damaged, next_rewrite, rewrite_failed, rewritten }
    }

    fn log_damaged(&mut self) -> Result<(), StoreError> {
        for id in self.store.damaged_erasures()? {
            if self.damaged.insert(id) {
                tracing::error!(%id, "an erasure cannot be read, so it cannot complete");
            }
        }
        Ok(())
    }

    /// Purges every erasure as far as possible, and rewrites files if it is time to.
    fn round(&mut self) -> Result<(), StoreError> {
        self.log_damaged()?;
        let unfinished = self.store.unfinished_erasures()?;
        self.failed.retain(|id, _| unfinished.iter().any(|unfinished| unfinished.id == *id));
        for Unfinished { tenant, id, .. } in unfinished {
            if self.failed.get(&id).is_some_and(|later| Instant::now() < later.at) {
                continue;
            }
            match self.purge(tenant, id) {
                Ok(()) => drop(self.failed.remove(&id)),
                Err(error) => {
                    tracing::error!(%id, %error, "an erasure could not be purged");
                    self.failed.insert(id, Later::after(self.failed.get(&id)));
                }
            }
        }
        self.complete()?;
        if self.rewritten.is_some()
            || Instant::now() < self.next_rewrite
            || self.stopping.load(Ordering::Relaxed)
        {
            return Ok(());
        }
        let start = Instant::now();
        match self.rewrite() {
            Ok(()) => {
                self.rewrite_failed = None;
                self.next_rewrite = Instant::now() + start.elapsed() * REST;
                self.complete()?;
            }
            Err(error) => {
                tracing::error!(%error, "erased data could not be removed from files");
                let later = Later::after(self.rewrite_failed.as_ref());
                self.next_rewrite = later.at.max(Instant::now() + start.elapsed() * REST);
                self.rewrite_failed = Some(later);
            }
        }
        Ok(())
    }

    fn purge(&self, tenant: Uuid, id: Uuid) -> Result<(), StoreError> {
        while !self.stopping.load(Ordering::Relaxed) {
            let start = Instant::now();
            let more = self.store.purge_step(tenant, id)?;
            // So that captures wait for the disk at most half of the time.
            thread::sleep(start.elapsed().min(LONGEST_PAUSE));
            if !more {
                break;
            }
        }
        Ok(())
    }

    /// Completes what was rewritten once the files from before are gone. Meanwhile, other
    /// erasures are purged.
    fn complete(&mut self) -> Result<(), StoreError> {
        let Some((erasures, replaced, next)) = &mut self.rewritten else { return Ok(()) };
        if Instant::now() < *next {
            return Ok(());
        }
        *next = Instant::now() + UNTIL_DELETED;
        if self.store.replaced_files_gone(replaced)? {
            self.store.complete_erasures(erasures, now)?;
            self.rewritten = None;
        }
        Ok(())
    }

    /// Rewrites the files for all that is purged, once the text index has followed.
    fn rewrite(&mut self) -> Result<(), IndexError> {
        let mut ready = self.store.unfinished_erasures()?;
        ready.retain(|Unfinished { tenant, erasure, .. }| {
            matches!(erasure.state, ErasureState::Purged { last_change }
                if self.index.position(*tenant).is_some_and(|position| position >= last_change))
        });
        if ready.is_empty() {
            return Ok(());
        }
        let start = Instant::now();
        let index = self.index.rewrite();
        let index_ms = start.elapsed().as_millis();
        let erasures = ready.len();
        // Trouble with the text index does not keep the data in other files.
        let replaced = match index {
            Ok(false) => None,
            _ => self.store.rewrite_files(&ready)?,
        };
        if index? && let Some(replaced) = replaced {
            self.rewritten = Some((ready, replaced, Instant::now()));
        }
        let all_ms = start.elapsed().as_millis();
        tracing::info!(erasures, index_ms, all_ms, "rewrote files with erased data");
        Ok(())
    }
}

impl Purger {
    pub fn start(store: Arc<Store>, index: Arc<TextIndex>) -> io::Result<Self> {
        let (stop, stopped) = mpsc::channel();
        let (ending, ended) = oneshot::channel();
        let stopping = Arc::new(AtomicBool::new(false));
        let mut work = Work::new(store, index, Arc::clone(&stopping));
        // Not a runtime task, since the runtime would wait for it.
        thread::Builder::new().name("purger".into()).spawn(move || {
            let (mut wait, mut failed) = (IDLE, None);
            // A dropped sender also means stop.
            while stopped.recv_timeout(wait) == Err(RecvTimeoutError::Timeout) {
                // A panic must not end purging while the server goes on.
                let round = catch_unwind(AssertUnwindSafe(|| work.round()));
                let error = match round {
                    Ok(Ok(())) => {
                        (wait, failed) = (IDLE, None);
                        continue;
                    }
                    Ok(Err(error)) => error.to_string(),
                    Err(_) => "it panicked".to_owned(),
                };
                tracing::error!(error, "erasures could not be purged");
                let later = Later::after(failed.as_ref());
                wait = later.at.saturating_duration_since(Instant::now());
                failed = Some(later);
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

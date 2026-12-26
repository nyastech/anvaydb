//! Keeps the index in step with the store's change log.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use anvay_core::{ScopePath, Timestamp};
use anvay_storage::{Change, LoggedChange, Store, StoreError};
use thiserror::Error;
use uuid::Uuid;

use crate::folder::Folder;
use crate::{Document, Entry, Generation, Hit, IndexError, Layer, Positions, Update};

/// Changes taken from one tenant before the others get their turn.
const CHANGES_PER_TENANT: usize = 200;
/// The same limit for tenants with large events.
const BYTES_PER_TENANT: usize = 1024 * 1024;
/// Text held in memory for one commit. An event can be 1 MiB.
const COMMIT_BYTES: usize = 8 * 1024 * 1024;
const REBUILD_PAGE: usize = 500;

/// No complete index exists, so there is no honest answer to a search.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("the text index is being rebuilt")]
pub struct Unavailable;

/// What one step did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    /// Every change is searchable.
    Idle,
    /// The changes found were applied. Newer ones may have come since.
    Applied,
    /// Some changes were applied, and others are known to wait.
    Behind,
    /// A new generation replaced a missing or unusable one.
    Rebuilt,
}

/// A generation and what it covers.
struct Live {
    id: Uuid,
    /// It can still answer, but no longer follow, so it must be replaced.
    stale: AtomicBool,
    generation: Generation,
    positions: Mutex<Positions>,
}

impl Live {
    const fn new(id: Uuid, generation: Generation, positions: Positions) -> Self {
        Self { id, stale: AtomicBool::new(false), generation, positions: Mutex::new(positions) }
    }

    fn position(&self, tenant: Uuid) -> u64 {
        let positions = self.positions.lock().unwrap_or_else(PoisonError::into_inner);
        positions.get(&tenant).copied().unwrap_or(0)
    }

    fn positions(&self) -> Positions {
        self.positions.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// The positions change only once a search can see what they cover.
    fn apply(&self, events: &[Changed], positions: Positions) -> Result<(), IndexError> {
        let updates: Vec<Update<'_>> = events.iter().map(Changed::update).collect();
        self.generation.apply(&updates, &positions)?;
        *self.positions.lock().unwrap_or_else(PoisonError::into_inner) = positions;
        Ok(())
    }
}

/// What an entry of the change log is about.
#[derive(Clone, Copy)]
enum Subject {
    Event(Uuid),
    Claim(Uuid),
    Belief(Uuid),
}

/// The present state of something that changed.
struct Changed {
    tenant: Uuid,
    subject: Subject,
    now: Option<Present>,
}

struct Present {
    scope: ScopePath,
    revision: u64,
    time: Timestamp,
    text: String,
}

impl Subject {
    fn read(self, store: &Store, tenant: Uuid) -> Result<Option<Present>, StoreError> {
        Ok(match self {
            Self::Event(id) => store.event_to_index(tenant, id)?.map(|event| Present {
                text: event.request.content.readable(),
                scope: event.request.scope,
                revision: event.sequence,
                time: event.request.observed_at,
            }),
            Self::Claim(id) => store.claim_to_index(tenant, id)?.map(|claim| Present {
                scope: claim.scope,
                revision: claim.sequence,
                time: claim.recorded_at,
                text: claim.text,
            }),
            Self::Belief(id) => store.belief_to_index(tenant, id)?.map(|belief| Present {
                scope: belief.scope,
                revision: belief.sequence,
                // It has no time of its own.
                time: Timestamp::from_micros(0),
                text: belief.text,
            }),
        })
    }

    const fn id(self) -> Uuid {
        let (Self::Event(id) | Self::Claim(id) | Self::Belief(id)) = self;
        id
    }
}

impl Changed {
    fn read(store: &Store, tenant: Uuid, subject: Subject) -> Result<Self, IndexError> {
        let now = match subject.read(store, tenant) {
            // One damaged record must not stop the indexing of all others.
            Err(error) if error.is_damage() => {
                let id = subject.id();
                tracing::error!(%id, %error, "a record cannot be read, so it is not searchable");
                None
            }
            other => other?,
        };
        Ok(Self { tenant, subject, now })
    }

    fn bytes(&self) -> usize {
        self.now.as_ref().map_or(0, |now| now.text.len())
    }

    fn update(&self) -> Update<'_> {
        let layer = match self.subject {
            Subject::Event(_) => Layer::Events,
            Subject::Claim(_) => Layer::Facts,
            Subject::Belief(_) => Layer::Beliefs,
        };
        let document = self.now.as_ref().map(|now| Document {
            layer,
            scope: &now.scope,
            revision: now.revision,
            observed_at: now.time,
            text: &now.text,
        });
        Update { tenant: self.tenant, event_id: self.subject.id(), document }
    }
}

const fn subject_of(change: Change) -> Subject {
    match change {
        Change::Insert { event_id }
        | Change::Replace { event_id }
        | Change::Remove { event_id } => Subject::Event(event_id),
        Change::Claim { claim_id } => Subject::Claim(claim_id),
        Change::Belief { belief_id } => Subject::Belief(belief_id),
    }
}

/// The searchable text of a store. Call [`Self::step`] from one place only.
pub struct TextIndex {
    store: Arc<Store>,
    folder: Folder,
    live: RwLock<Option<Arc<Live>>>,
    stopping: AtomicBool,
    /// Held while the index is built or its files are rewritten.
    building: Mutex<()>,
}

impl TextIndex {
    /// Opens the live generation. If there is none that can be used, searches
    /// are unavailable until [`Self::step`] has built one.
    #[must_use]
    pub fn open(store: Arc<Store>, data_dir: &Path) -> Self {
        let folder = Folder::new(data_dir, store.store_id());
        let live = open_live(&store, &folder).unwrap_or_else(|error| {
            tracing::warn!(%error, "the text index cannot be used and will be rebuilt");
            None
        });
        Self {
            store,
            folder,
            live: RwLock::new(live.map(Arc::new)),
            stopping: AtomicBool::new(false),
            building: Mutex::default(),
        }
    }

    fn live(&self) -> Option<Arc<Live>> {
        self.live.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn set_live(&self, live: Option<Arc<Live>>) {
        *self.live.write().unwrap_or_else(PoisonError::into_inner) = live;
    }

    /// The newest change of the tenant that searches can see, or `None` while no
    /// complete index exists.
    #[must_use]
    pub fn position(&self, tenant: Uuid) -> Option<u64> {
        self.live().map(|live| live.position(tenant))
    }

    /// Changes that searches cannot see yet, over all tenants, or `None` while no
    /// complete index exists.
    ///
    /// # Errors
    /// Fails if the store cannot be read.
    pub fn lag(&self) -> Result<Option<u64>, IndexError> {
        let Some(live) = self.live() else { return Ok(None) };
        let covered = live.positions();
        let behind = newest(&self.store)?.into_iter().map(|(tenant, newest)| {
            newest.saturating_sub(covered.get(&tenant).copied().unwrap_or(0))
        });
        Ok(Some(behind.sum()))
    }

    /// Events of exactly this scope that may match, best first. Read each from
    /// the store before showing it.
    ///
    /// # Errors
    /// Fails while no complete index exists.
    pub fn search(
        &self, tenant: Uuid, scope: &ScopePath, text: &str, limit: usize,
    ) -> Result<Vec<Hit>, Unavailable> {
        self.search_layer(tenant, Layer::Events, scope, text, limit)
    }

    /// Like [`Self::search`], for claims.
    ///
    /// # Errors
    /// Fails while no complete index exists.
    pub fn search_facts(
        &self, tenant: Uuid, scope: &ScopePath, text: &str, limit: usize,
    ) -> Result<Vec<Hit>, Unavailable> {
        self.search_layer(tenant, Layer::Facts, scope, text, limit)
    }

    /// Like [`Self::search`], for beliefs.
    ///
    /// # Errors
    /// Fails while no complete index exists.
    pub fn search_beliefs(
        &self, tenant: Uuid, scope: &ScopePath, text: &str, limit: usize,
    ) -> Result<Vec<Hit>, Unavailable> {
        self.search_layer(tenant, Layer::Beliefs, scope, text, limit)
    }

    fn search_layer(
        &self, tenant: Uuid, layer: Layer, scope: &ScopePath, text: &str, limit: usize,
    ) -> Result<Vec<Hit>, Unavailable> {
        let live = self.live().ok_or(Unavailable)?;
        live.generation.search_layer(tenant, layer, scope, text, limit).map_err(|error| {
            tracing::error!(%error, "the text index cannot be read and will be rebuilt");
            self.retire(&live);
            Unavailable
        })
    }

    /// Stops using a damaged generation, unless it has been replaced already.
    fn retire(&self, damaged: &Arc<Live>) {
        let mut live = self.live.write().unwrap_or_else(PoisonError::into_inner);
        if live.as_ref().is_some_and(|live| Arc::ptr_eq(live, damaged)) {
            *live = None;
        }
    }

    /// Applies the next changes in one commit, or builds the index if there is
    /// none.
    ///
    /// # Errors
    /// Fails without losing any change, so call it again later.
    pub fn step(&self) -> Result<Progress, IndexError> {
        let live = self.live();
        let Some(live) = live.as_ref().filter(|live| !live.stale.load(Ordering::Relaxed)) else {
            // Without one in use, the one on disk may still open at the next start.
            self.rebuild(live.map(|live| live.id).or_else(|| self.folder.live()))?;
            return Ok(Progress::Rebuilt);
        };
        match follow(&self.store, live) {
            Ok(progress) => Ok(progress),
            Err(error) => {
                // A rebuild reads the events instead of the damaged log, and
                // replaces lost files. It would not help against a full disk.
                let damaged = match &error {
                    IndexError::Store(error) => error.is_damage(),
                    _ => !live.generation.is_intact(),
                };
                if damaged {
                    tracing::error!("the text index cannot follow and will be rebuilt");
                    live.stale.store(true, Ordering::Relaxed);
                }
                Err(error)
            }
        }
    }

    /// Ends a rebuild early, so that the store can be closed. Its folder is then
    /// removed.
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::Relaxed);
    }

    /// Rewrites every file that still has text of removed documents, which are otherwise
    /// only marked. Returns `false` if some may be left. It covers what the live
    /// generation had applied before the call, and can run beside [`Self::step`].
    ///
    /// # Errors
    /// Fails if the files cannot be read or written.
    pub fn rewrite(&self) -> Result<bool, IndexError> {
        // A generation that is being built may have read a text before it was removed.
        let _building = self.building.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(live) = self.live() else { return Ok(false) };
        // An earlier generation that could not be removed still has all its text.
        // What can be removed goes nevertheless.
        let cleaned = self.folder.clean(Some(live.id));
        let rewritten = live.generation.rewrite()?;
        // Or a power loss could bring the files back.
        self.folder.sync(live.id)?;
        cleaned?;
        Ok(rewritten)
    }

    /// `keep` stays until the new generation replaces it.
    fn rebuild(&self, keep: Option<Uuid>) -> Result<(), IndexError> {
        let _building = self.building.lock().unwrap_or_else(PoisonError::into_inner);
        // What earlier attempts left behind could fill the disk.
        clean(&self.folder, keep);
        let id = self.folder.start()?;
        let result = self.build(id);
        if result.is_err() && self.folder.live() != Some(id) {
            // Or repeated attempts on a full disk would keep it full.
            if let Err(error) = self.folder.remove(id) {
                tracing::warn!(%error, "an unfinished text index was not removed");
            }
        }
        result
    }

    fn build(&self, id: Uuid) -> Result<(), IndexError> {
        let generation = Generation::create(&self.folder.path(id))?;
        let live = Live::new(id, generation, Positions::new());
        // Noted before the first event is read. See decision 0007.
        let mut noted = newest(&self.store)?;
        for (tenant, position) in &mut noted {
            let mut layers = [Layer::Events, Layer::Facts, Layer::Beliefs].into_iter();
            let filled = layers.try_for_each(|layer| self.fill(&live, *tenant, layer));
            match filled {
                Err(IndexError::Store(error)) if error.is_damage() => {
                    tracing::error!(%error, "a list of events is damaged; replaying all changes");
                    *position = 0;
                }
                filled => filled?,
            }
        }
        live.apply(&[], noted)?;
        // Only up to here. Under constant writes the end itself may never be
        // reached, and an index that lags a little is better than none.
        let goal = newest(&self.store)?;
        while goal.iter().any(|(tenant, end)| live.position(*tenant) < *end) {
            self.check_running()?;
            if follow(&self.store, &live)? == Progress::Idle {
                return Err(IndexError::Damaged("the change log ended too early"));
            }
        }
        self.folder.publish(id)?;
        self.set_live(Some(Arc::new(live)));
        // Open readers keep the files they use until they are done.
        clean(&self.folder, Some(id));
        Ok(())
    }

    fn check_running(&self) -> Result<(), IndexError> {
        if self.stopping.load(Ordering::Relaxed) { Err(IndexError::Stopped) } else { Ok(()) }
    }

    /// Adds every event, claim or belief that the tenant has now. Later ones are in the
    /// change log.
    fn fill(&self, live: &Live, tenant: Uuid, layer: Layer) -> Result<(), IndexError> {
        let mut after = None;
        loop {
            self.check_running()?;
            let page = match layer {
                Layer::Events => self.store.event_ids_after(tenant, after, REBUILD_PAGE),
                Layer::Facts => self.store.claim_ids_after(tenant, after, REBUILD_PAGE),
                Layer::Beliefs => self.store.belief_ids_after(tenant, after, REBUILD_PAGE),
            }?;
            let Some(last) = page.last() else { return Ok(()) };
            after = Some(*last);
            // Waiting for an empty page could take for ever while events arrive.
            let ended = page.len() < REBUILD_PAGE;
            let mut events = Vec::new();
            let mut bytes = 0;
            for id in page {
                let subject = match layer {
                    Layer::Events => Subject::Event(id),
                    Layer::Facts => Subject::Claim(id),
                    Layer::Beliefs => Subject::Belief(id),
                };
                let event = Changed::read(&self.store, tenant, subject)?;
                bytes += event.bytes();
                events.push(event);
                if bytes >= COMMIT_BYTES {
                    self.check_running()?;
                    live.apply(&std::mem::take(&mut events), Positions::new())?;
                    bytes = 0;
                }
            }
            live.apply(&events, Positions::new())?;
            if ended {
                return Ok(());
            }
        }
    }

    /// What the index holds, for tests that compare two of them.
    #[doc(hidden)]
    #[must_use]
    pub fn entries(&self) -> Option<Vec<Entry>> {
        self.live()?.generation.entries().ok()
    }
}

fn clean(folder: &Folder, keep: Option<Uuid>) {
    if let Err(error) = folder.clean(keep) {
        tracing::warn!(%error, "an old text index was not removed");
    }
}

/// The newest change of every tenant.
fn newest(store: &Store) -> Result<Positions, IndexError> {
    let tenants = store.tenants()?;
    let newest = |tenant| Ok((tenant, store.newest_change(tenant)?));
    tenants.into_iter().map(newest).collect()
}

fn open_live(store: &Store, folder: &Folder) -> Result<Option<Live>, IndexError> {
    let Some(id) = folder.live() else { return Ok(None) };
    let generation = Generation::open(&folder.path(id))?;
    let positions = generation.positions()?;
    for (tenant, position) in &positions {
        if *position > store.newest_change(*tenant)? {
            return Err(IndexError::Damaged("it is ahead of the store"));
        }
    }
    // A crash can leave an old or unfinished one behind.
    clean(folder, Some(id));
    Ok(Some(Live::new(id, generation, positions)))
}

/// Applies some of the changes that `live` does not cover yet, from every tenant
/// that has any. Returns whether there were some.
fn follow(store: &Store, live: &Live) -> Result<Progress, IndexError> {
    let mut positions = live.positions();
    let mut events = Vec::new();
    let (mut bytes, mut progress) = (0, Progress::Idle);
    for tenant in store.tenants()? {
        let position = positions.get(&tenant).copied().unwrap_or(0);
        let newest = store.newest_change(tenant)?;
        if newest == position {
            continue;
        }
        let mut share = 0;
        for LoggedChange { sequence, change } in
            store.changes_after(tenant, position, CHANGES_PER_TENANT)?
        {
            let event = Changed::read(store, tenant, subject_of(change))?;
            share += event.bytes();
            events.push(event);
            positions.insert(tenant, sequence);
            if share >= BYTES_PER_TENANT {
                break;
            }
        }
        bytes += share;
        if positions.get(&tenant).is_none_or(|position| *position < newest) {
            progress = Progress::Behind;
        } else if progress == Progress::Idle {
            progress = Progress::Applied;
        }
        if bytes >= COMMIT_BYTES {
            live.apply(&std::mem::take(&mut events), positions.clone())?;
            bytes = 0;
        }
    }
    if !events.is_empty() {
        live.apply(&events, positions)?;
    }
    Ok(progress)
}

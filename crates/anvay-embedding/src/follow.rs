use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anvay_storage::{Change, Embedded, Store, StoreError, UnitVector, VectorSet, VectorUpdate};
use thiserror::Error;
use tokio::task::spawn_blocking;
use uuid::Uuid;

use crate::{Provider, ProviderError};

/// Changes of one tenant per round, so that a large backlog leaves room for the
/// others.
const MOST_CHANGES: usize = 64;
/// Models commonly accept 8,192 tokens, and a token has at least one byte. The
/// rest of a longer text does not count towards its vector.
const MAX_TEXT_BYTES: usize = 8 * 1024;
/// A model may accept less than that. Below this length, it is not the length.
const SHORTEST_TEXT: usize = 512;
/// Any working provider accepts this.
const PROBE: &str = "test";
/// How often a text may fail alone, while the provider works for others. With a
/// first wait of a second, doubled each time, that takes two minutes.
const MOST_TRIES: u32 = 8;
const TOO_MANY: ProviderError = ProviderError::Status(429);
/// A damaged change log rarely repairs itself.
const AFTER_DAMAGE: Duration = Duration::from_secs(60);

#[derive(Debug, Error)]
pub enum EmbeddingError {
    #[error(transparent)]
    Provider(#[from] ProviderError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("a storage call was cut short")]
    Interrupted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Progress {
    /// Every event that can be read has been handled.
    Idle,
    /// Some were handled, or wait to be tried again.
    Applied,
    /// There is more to do at once.
    Behind,
}

/// Counts since the server started.
#[derive(Debug, Default)]
struct Counters {
    embedded: AtomicU64,
    skipped: AtomicU64,
    failures: AtomicU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Totals {
    pub embedded: u64,
    pub skipped: u64,
    pub failures: u64,
}

/// One event of a round, as it was when its text was read.
struct Pending {
    event_id: Uuid,
    /// Its latest change and text, or nothing if it is gone or damaged.
    state: Option<(u64, String)>,
}

/// How to go on with a tenant that had trouble.
#[derive(Clone, Copy)]
struct Care {
    /// Changes per round.
    limit: usize,
    /// How often the next text has failed alone.
    tries: u32,
    /// How often a quota has kept it waiting.
    waits: u32,
    not_before: Option<Instant>,
    damaged: bool,
}

impl Default for Care {
    fn default() -> Self {
        Self { limit: MOST_CHANGES, tries: 0, waits: 0, not_before: None, damaged: false }
    }
}

/// Keeps the vectors of one model up to date.
pub struct Embeddings {
    store: Arc<Store>,
    provider: Provider,
    set: VectorSet,
    counters: Counters,
    care: Mutex<HashMap<Uuid, Care>>,
    /// The tenant at which a round broke off. The next one ends with it.
    last: Mutex<Option<Uuid>>,
}

fn shorten(text: &str) -> String {
    let mut text = text.trim().to_owned();
    text.truncate(text.floor_char_boundary(MAX_TEXT_BYTES));
    text.shrink_to_fit();
    text
}

/// Up to `limit` changes of a tenant: the position after them, and the events
/// that they are about, each once.
fn read(
    store: &Store, set: &VectorSet, tenant: Uuid, limit: usize,
) -> Result<(u64, Vec<Pending>), StoreError> {
    let mut position = store.vector_position(set, tenant)?;
    let mut events = BTreeMap::new();
    for logged in store.changes_after(tenant, position, limit)? {
        position = logged.sequence;
        let (Change::Insert { event_id }
        | Change::Replace { event_id }
        | Change::Remove { event_id }) = logged.change
        else {
            // Facts get no vectors.
            continue;
        };
        if events.contains_key(&event_id) {
            continue;
        }
        let state = match store.event_to_index(tenant, event_id) {
            Err(error) if error.is_damage() => {
                tracing::error!(%event_id, %error, "an event cannot be read, so it gets no vector");
                None
            }
            event => {
                event?.map(|event| (event.sequence, shorten(&event.request.content.readable())))
            }
        };
        events.insert(event_id, state);
    }
    let events = events.into_iter().map(|(event_id, state)| Pending { event_id, state });
    Ok((position, events.collect()))
}

impl Embeddings {
    /// # Errors
    /// Fails unless the store was opened for vectors.
    pub fn new(store: Arc<Store>, provider: Provider) -> Result<Self, StoreError> {
        let set = store.vector_set(provider.space())?;
        Ok(Self {
            store,
            provider,
            set,
            counters: Counters::default(),
            care: Mutex::default(),
            last: Mutex::default(),
        })
    }

    #[must_use]
    pub const fn set(&self) -> &VectorSet {
        &self.set
    }

    #[must_use]
    pub const fn minimum_similarity(&self) -> f32 {
        self.provider.minimum_similarity()
    }

    #[must_use]
    pub fn totals(&self) -> Totals {
        let Counters { embedded, skipped, failures } = &self.counters;
        let [embedded, skipped, failures] =
            [embedded, skipped, failures].map(|counter| counter.load(Ordering::Relaxed));
        Totals { embedded, skipped, failures }
    }

    /// Changes that have not been handled yet, over all tenants.
    ///
    /// # Errors
    /// Fails if a position cannot be read.
    pub fn lag(&self) -> Result<u64, StoreError> {
        let mut lag = 0;
        for tenant in self.store.tenants()? {
            let newest = self.store.newest_change(tenant)?;
            lag += newest.saturating_sub(self.store.vector_position(&self.set, tenant)?);
        }
        Ok(lag)
    }

    /// The vector to search with.
    ///
    /// # Errors
    /// Fails if the provider does not answer within `limit`.
    pub async fn query(&self, text: &str, limit: Duration) -> Result<UnitVector, ProviderError> {
        let text = shorten(text);
        let vectors = self.provider.embed(&[&text], limit).await?;
        vectors.into_iter().next().ok_or(ProviderError::Unusable("it has no vector"))
    }

    async fn storage<T: Send + 'static>(
        &self, call: impl FnOnce(&Store, &VectorSet) -> Result<T, StoreError> + Send + 'static,
    ) -> Result<T, EmbeddingError> {
        let (store, set) = (Arc::clone(&self.store), self.set.clone());
        let result = spawn_blocking(move || call(&store, &set)).await;
        Ok(result.map_err(|_| EmbeddingError::Interrupted)??)
    }

    /// Handles the next changes of every tenant. Once none is left, it deletes
    /// the vectors of earlier models.
    ///
    /// # Errors
    /// Fails if the provider or the store does. What was not stored is tried
    /// again by the next call.
    pub async fn step(&self) -> Result<Progress, EmbeddingError> {
        let result = self.round().await;
        if result.is_err() {
            self.counters.failures.fetch_add(1, Ordering::Relaxed);
        }
        result
    }

    fn care(&self, tenant: Uuid) -> Care {
        let care = self.care.lock().unwrap_or_else(PoisonError::into_inner);
        care.get(&tenant).copied().unwrap_or_default()
    }

    fn set_care(&self, tenant: Uuid, care: Care) {
        self.care.lock().unwrap_or_else(PoisonError::into_inner).insert(tenant, care);
    }

    async fn round(&self) -> Result<Progress, EmbeddingError> {
        // Otherwise the provider would be paid for vectors that cannot be kept.
        if !self.store.is_writable() {
            return Err(StoreError::WritesDisabled.into());
        }
        let mut tenants = self.storage(|store, _| store.tenants()).await?;
        let last = *self.last.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(place) = tenants.iter().position(|tenant| Some(*tenant) == last) {
            tenants.rotate_left(place + 1);
        }
        let (mut progress, mut damaged) = (Progress::Idle, false);
        for tenant in tenants {
            let care = self.care(tenant);
            if care.not_before.is_some_and(|time| Instant::now() < time) {
                damaged |= care.damaged;
                if !care.damaged {
                    progress = progress.max(Progress::Applied);
                }
                continue;
            }
            match self.advance(tenant, care).await {
                Ok(done) => progress = progress.max(done),
                // Only this tenant's log is damaged. The others go on.
                Err(EmbeddingError::Store(error)) if error.is_damage() => {
                    tracing::error!(%error, "the changes of a tenant cannot be embedded");
                    self.counters.failures.fetch_add(1, Ordering::Relaxed);
                    damaged = true;
                    let not_before = Some(Instant::now() + AFTER_DAMAGE);
                    self.set_care(tenant, Care { not_before, damaged: true, ..care });
                }
                Err(error) => {
                    *self.last.lock().unwrap_or_else(PoisonError::into_inner) = Some(tenant);
                    return Err(error);
                }
            }
        }
        // The vectors of an earlier model may be all that a damaged tenant has.
        if progress == Progress::Idle && !damaged {
            self.storage(drop_others).await?;
        }
        Ok(progress)
    }

    /// Handles one batch of a tenant. It fails only if the provider or the store
    /// does not work, and not because of what this tenant's texts are.
    async fn advance(&self, tenant: Uuid, care: Care) -> Result<Progress, EmbeddingError> {
        let read = move |store: &Store, set: &VectorSet| {
            if store.vector_position(set, tenant)? == store.newest_change(tenant)? {
                return Ok(None);
            }
            read(store, set, tenant, care.limit).map(Some)
        };
        let Some((position, events)) = self.storage(read).await? else {
            return Ok(Progress::Idle);
        };
        // A text without words has no meaning to embed.
        let texts: Vec<&str> = events
            .iter()
            .filter_map(|event| Some(event.state.as_ref()?.1.as_str()))
            .filter(|text| !text.trim().is_empty())
            .collect();
        let results = match self.embed(tenant, &events, &texts).await? {
            Ok(vectors) => vectors.into_iter().map(Embedded::Vector).collect(),
            Err(error) => {
                let sizes = (events.len(), texts.len());
                if let Some(progress) = self.recover(tenant, care, sizes, error).await? {
                    return Ok(progress);
                }
                vec![Embedded::Skipped]
            }
        };
        let more = self.keep(tenant, position, events, results).await?;
        // Grows slowly, since too large a batch can cost a whole time limit.
        let limit = (care.limit + 1).min(MOST_CHANGES);
        self.set_care(tenant, Care { limit, ..Care::default() });
        Ok(if more { Progress::Behind } else { Progress::Applied })
    }

    /// Decides how to go on after a failure with this many events and texts.
    /// Returns `None` if the one text has failed for good.
    async fn recover(
        &self, tenant: Uuid, care: Care, (events, texts): (usize, usize), error: ProviderError,
    ) -> Result<Option<Progress>, ProviderError> {
        if texts > 1 {
            // The next rounds find the text, or a size that is quick enough. The
            // provider may still be busy with this batch, so what it says next must
            // not decide this.
            self.set_care(tenant, Care { limit: events.div_ceil(2), ..Care::default() });
            self.require_provider(error).await?;
            return Ok(Some(Progress::Behind));
        }
        self.require_provider(error).await?;
        // A quota can refuse real texts and still accept the short one. That is not
        // the text's fault, so it only waits.
        let (tries, waits) = if error == TOO_MANY {
            (care.tries, (care.waits + 1).min(MOST_TRIES - 1))
        } else {
            (care.tries + 1, 0)
        };
        if error == ProviderError::Refused || tries == MOST_TRIES {
            return Ok(None);
        }
        let doubled = tries.max(waits) - 1;
        let not_before = Some(Instant::now() + self.provider.retry() * 2_u32.pow(doubled));
        let care = Care { limit: 1, tries, waits, not_before, damaged: false };
        self.set_care(tenant, care);
        Ok(Some(Progress::Applied))
    }

    /// Stores what came of a batch, and returns whether more changes wait.
    async fn keep(
        &self, tenant: Uuid, position: u64, events: Vec<Pending>, results: Vec<Embedded>,
    ) -> Result<bool, EmbeddingError> {
        let skipped = results.iter().filter(|result| **result == Embedded::Skipped).count();
        let embedded = results.len() - skipped;
        let mut results = results.into_iter();
        let mut updates = Vec::with_capacity(events.len());
        for Pending { event_id, state } in events {
            let embedded = match state {
                Some((sequence, text)) if !text.trim().is_empty() => {
                    let result = results.next().ok_or(EmbeddingError::Interrupted)?;
                    if result == Embedded::Skipped {
                        tracing::warn!(%event_id, "the embedding provider cannot embed this event");
                    }
                    Some((sequence, result))
                }
                _ => None,
            };
            updates.push(VectorUpdate { event_id, embedded });
        }
        let write = move |store: &Store, set: &VectorSet| {
            store.store_vectors(set, tenant, position, &updates)?;
            Ok(store.newest_change(tenant)? > position)
        };
        let more = self.storage(write).await?;
        self.counters.embedded.fetch_add(embedded as u64, Ordering::Relaxed);
        self.counters.skipped.fetch_add(skipped as u64, Ordering::Relaxed);
        Ok(more)
    }

    /// One vector per text. A single text that is refused is cut shorter, since
    /// some models accept little. The outer error is the store's.
    async fn embed(
        &self, tenant: Uuid, events: &[Pending], texts: &[&str],
    ) -> Result<Result<Vec<UnitVector>, ProviderError>, EmbeddingError> {
        if texts.is_empty() {
            return Ok(Ok(Vec::new()));
        }
        let result = self.provider.embed(texts, self.provider.timeout()).await;
        let (&[mut text], Err(ProviderError::Refused)) = (texts, &result) else {
            return Ok(result);
        };
        while text.len() > SHORTEST_TEXT {
            // The event may have been erased while the provider had it.
            if !self.is_current(tenant, events).await? {
                break;
            }
            text = text.get(..text.floor_char_boundary(text.len() / 2)).unwrap_or_default();
            let result = self.provider.embed(&[text], self.provider.timeout()).await;
            if !matches!(result, Err(ProviderError::Refused)) {
                return Ok(result);
            }
        }
        Ok(result)
    }

    /// Whether the store still has the events whose texts are sent as they were read.
    async fn is_current(&self, tenant: Uuid, events: &[Pending]) -> Result<bool, EmbeddingError> {
        let sent = |event: &Pending| {
            let (sequence, text) = event.state.as_ref()?;
            (!text.trim().is_empty()).then_some((event.event_id, *sequence))
        };
        let read: Vec<_> = events.iter().filter_map(sent).collect();
        let check = move |store: &Store, _: &VectorSet| {
            for (event_id, sequence) in read {
                let now = match store.event_to_index(tenant, event_id) {
                    Err(error) if error.is_damage() => None,
                    event => event?,
                };
                if now.is_none_or(|event| event.sequence != sequence) {
                    return Ok(false);
                }
            }
            Ok(true)
        };
        self.storage(check).await
    }

    /// Finds out whether a failure is due to the texts. If the provider does not
    /// work at all, no text may be blamed, so this returns the failure. Some
    /// providers refuse everything if the model is wrong.
    async fn require_provider(&self, error: ProviderError) -> Result<(), ProviderError> {
        if self.provider.embed(&[PROBE], self.provider.timeout() / 3).await.is_err() {
            return Err(error);
        }
        if error != ProviderError::Refused {
            tracing::warn!(%error, "a batch could not be embedded, though the provider works");
            self.counters.failures.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }
}

fn drop_others(store: &Store, set: &VectorSet) -> Result<(), StoreError> {
    for other in store.vector_sets()? {
        if other != *set {
            store.drop_vector_set(&other)?;
            tracing::info!(model = other.space().model, "deleted the vectors of an earlier model");
        }
    }
    Ok(())
}

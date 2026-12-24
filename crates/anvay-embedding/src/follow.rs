use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anvay_storage::{Change, Embedded, Store, StoreError, UnitVector, VectorSet, VectorUpdate};
use thiserror::Error;
use tokio::task::spawn_blocking;
use uuid::Uuid;

use crate::{Provider, ProviderError};

/// Changes of one tenant per round, so that a large backlog leaves room for the
/// others.
const CHANGES_PER_TENANT: usize = 64;
/// Models commonly accept 8,192 tokens, and a token has at least one byte. The
/// rest of a longer text does not count towards its vector.
const MAX_TEXT_BYTES: usize = 8 * 1024;
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Any working provider accepts this.
const PROBE: &str = "test";

#[derive(Debug, Error)]
pub enum EmbeddingError {
    #[error(transparent)]
    Provider(#[from] ProviderError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("a storage call was cut short")]
    Interrupted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    /// Every event has been handled.
    Idle,
    /// Some were handled, and there may be more.
    Applied,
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

/// Keeps the vectors of one model up to date.
pub struct Embeddings {
    store: Arc<Store>,
    provider: Provider,
    set: VectorSet,
    counters: Counters,
}

fn shorten(mut text: String) -> String {
    text.truncate(text.floor_char_boundary(MAX_TEXT_BYTES));
    text
}

/// The next changes of a tenant: the position after them, and the events that
/// they are about, each once.
fn read(store: &Store, set: &VectorSet, tenant: Uuid) -> Result<(u64, Vec<Pending>), StoreError> {
    let mut position = store.vector_position(set, tenant)?;
    let mut events = BTreeMap::new();
    for logged in store.changes_after(tenant, position, CHANGES_PER_TENANT)? {
        position = logged.sequence;
        let (Change::Insert { event_id }
        | Change::Replace { event_id }
        | Change::Remove { event_id }) = logged.change;
        if events.contains_key(&event_id) {
            continue;
        }
        let state = match store.event_to_index(tenant, event_id) {
            Err(error) if error.is_damage() => {
                tracing::error!(%event_id, %error, "an event cannot be read, so it gets no vector");
                None
            }
            event => {
                event?.map(|event| (event.sequence, shorten(event.request.content.readable())))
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
        Ok(Self { store, provider, set, counters: Counters::default() })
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
        let end = text.floor_char_boundary(MAX_TEXT_BYTES);
        let text = text.get(..end).unwrap_or(text);
        let vectors = self.provider.embed(&[text], limit).await?;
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

    async fn round(&self) -> Result<Progress, EmbeddingError> {
        let mut progress = Progress::Idle;
        let mut damaged = None;
        for tenant in self.storage(|store, _| store.tenants()).await? {
            match self.advance(tenant).await {
                Ok(false) => {}
                Ok(true) => progress = Progress::Applied,
                // Only this tenant's log is damaged. The others go on.
                Err(EmbeddingError::Store(error)) if error.is_damage() => damaged = Some(error),
                Err(error) => return Err(error),
            }
        }
        if progress == Progress::Idle {
            if let Some(error) = damaged {
                return Err(error.into());
            }
            self.storage(drop_others).await?;
        }
        Ok(progress)
    }

    /// Returns `false` if the tenant has no changes left.
    async fn advance(&self, tenant: Uuid) -> Result<bool, EmbeddingError> {
        let read = move |store: &Store, set: &VectorSet| {
            if store.vector_position(set, tenant)? == store.newest_change(tenant)? {
                return Ok(None);
            }
            read(store, set, tenant).map(Some)
        };
        let Some((position, events)) = self.storage(read).await? else { return Ok(false) };
        let texts = events.iter().filter_map(|event| Some(event.state.as_ref()?.1.as_str()));
        let mut results = self.embed(&texts.collect::<Vec<_>>()).await?.into_iter();
        let mut updates = Vec::with_capacity(events.len());
        for Pending { event_id, state } in events {
            let embedded = match state {
                None => None,
                Some((sequence, _)) => {
                    let result = results.next().ok_or(EmbeddingError::Interrupted)?;
                    let skipped = result == Embedded::Skipped;
                    let counter =
                        if skipped { &self.counters.skipped } else { &self.counters.embedded };
                    counter.fetch_add(1, Ordering::Relaxed);
                    if skipped {
                        tracing::warn!(%event_id, "the embedding provider refuses this event");
                    }
                    Some((sequence, result))
                }
            };
            updates.push(VectorUpdate { event_id, embedded });
        }
        let write = move |store: &Store, set: &VectorSet| {
            store.store_vectors(set, tenant, position, &updates)
        };
        self.storage(write).await?;
        Ok(true)
    }

    /// One result per text. A refused batch is halved until the refused texts are
    /// alone.
    async fn embed(&self, texts: &[&str]) -> Result<Vec<Embedded>, EmbeddingError> {
        let mut results = vec![Embedded::Skipped; texts.len()];
        // A text without words has no meaning to embed.
        let wanted: Vec<usize> = (0..texts.len())
            .filter(|n| texts.get(*n).is_some_and(|text| !text.trim().is_empty()))
            .collect();
        let mut left = if wanted.is_empty() { Vec::new() } else { vec![wanted.as_slice()] };
        let mut works = false;
        while let Some(part) = left.pop() {
            let batch: Vec<&str> = part.iter().filter_map(|n| texts.get(*n).copied()).collect();
            match self.provider.embed(&batch, CALL_TIMEOUT).await {
                Ok(vectors) => {
                    works = true;
                    for (n, vector) in part.iter().zip(vectors) {
                        if let Some(result) = results.get_mut(*n) {
                            *result = Embedded::Vector(vector);
                        }
                    }
                }
                Err(ProviderError::Refused) if part.len() > 1 => {
                    let (first, second) = part.split_at(part.len() / 2);
                    left.extend([second, first]);
                }
                // Some providers refuse everything this way if the model is wrong.
                // That must not skip any event.
                Err(ProviderError::Refused) => {
                    if !works {
                        self.provider.embed(&[PROBE], CALL_TIMEOUT).await?;
                        works = true;
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(results)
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

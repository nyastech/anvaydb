//! Finds the events of one scope that match a query, for callers who may see
//! them. See `docs/decisions/0007-text-search.md`.

use std::sync::Arc;

use anvay_core::{Action, Modality, Principal, ScopePath, Timestamp};
use anvay_index::{Hit, TextIndex, Unavailable};
use anvay_storage::{Event, Identity, Store, StoreError};
use thiserror::Error;
use uuid::Uuid;

/// Candidates fetched beyond the limit, in case some have changed since.
const SPARE: usize = 20;
/// Changes looked at to tell whether a scope's index is behind.
const MAX_PENDING: usize = 200;

#[derive(Debug, Error)]
pub enum RecallError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Unavailable(#[from] Unavailable),
}

/// Possible results, not yet read from the store. Nothing here may reach a
/// caller except through [`Recall::deliver`].
pub struct Candidates {
    scope: ScopePath,
    hits: Vec<Hit>,
    limit: usize,
    up_to_date: bool,
}

/// One event, with its content as readable text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub event_id: Uuid,
    pub scope: ScopePath,
    pub actor: Principal,
    pub modality: Modality,
    pub text: String,
    /// The text was cut to fit the budget. A lookup returns all of it.
    pub truncated: bool,
    pub observed_at: Timestamp,
    pub recorded_at: Timestamp,
    pub labels: Vec<String>,
}

/// Results, best first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pack {
    pub events: Vec<Found>,
    /// False if the scope has events that the search could not see yet.
    pub up_to_date: bool,
}

/// Answers recalls from one store and its index.
#[derive(Clone)]
pub struct Recall {
    store: Arc<Store>,
    index: Arc<TextIndex>,
}

impl Recall {
    #[must_use]
    pub const fn new(store: Arc<Store>, index: Arc<TextIndex>) -> Self {
        Self { store, index }
    }

    /// Finds up to `limit` events of exactly this scope that match any word of
    /// `query`.
    ///
    /// # Errors
    /// Returns [`StoreError::Denied`] unless the caller may recall the scope,
    /// and [`Unavailable`] while no complete index exists.
    pub fn search(
        &self, identity: &Identity, scope: &ScopePath, query: &str, limit: usize,
        clock: impl FnOnce() -> Timestamp,
    ) -> Result<Candidates, RecallError> {
        self.store.check_access(identity, scope, Action::Recall, clock)?;
        let mut candidates =
            Candidates { scope: scope.clone(), hits: Vec::new(), limit, up_to_date: true };
        if limit == 0 {
            return Ok(candidates);
        }
        let tenant = identity.tenant();
        // Read before the search, which may already see more than this.
        let position = self.index.position(tenant).ok_or(Unavailable)?;
        candidates.up_to_date =
            !self.store.scope_changed_after(tenant, scope, position, MAX_PENDING)?;
        candidates.hits = self.index.search(tenant, scope, query, limit + SPARE)?;
        Ok(candidates)
    }

    /// Reads the candidates from the store and checks access again. Their texts
    /// take at most `text_budget` bytes together. Each may use an equal share of
    /// what those before it left over.
    ///
    /// # Errors
    /// Returns [`StoreError::Denied`] unless the caller may still recall the
    /// scope.
    pub fn deliver(
        &self, identity: &Identity, candidates: Candidates, text_budget: usize,
        clock: impl FnOnce() -> Timestamp,
    ) -> Result<Pack, RecallError> {
        let Candidates { scope, hits, limit, mut up_to_date } = candidates;
        let expected = hits.len().min(limit);
        let hits = hits.into_iter().map(|hit| (hit.event_id, hit.revision));
        let mut left = text_budget;
        let mut events = Vec::new();
        if limit > 0 {
            let unchanged = self.store.recall(identity, &scope, hits, clock, |event| {
                let share = left / expected.saturating_sub(events.len()).max(1);
                let found = shorten(event, share);
                left -= found.text.len();
                events.push(found);
                events.len() < limit
            })?;
            up_to_date &= unchanged;
        }
        Ok(Pack { events, up_to_date })
    }
}

fn shorten(event: Event, share: usize) -> Found {
    let mut text = event.request.content.readable();
    let truncated = text.len() > share;
    if truncated {
        text.truncate(text.floor_char_boundary(share));
        text.shrink_to_fit();
    }
    Found {
        event_id: event.event_id,
        scope: event.request.scope,
        actor: event.actor,
        modality: event.request.modality,
        text,
        truncated,
        observed_at: event.request.observed_at,
        recorded_at: event.recorded_at,
        labels: event.request.labels,
    }
}

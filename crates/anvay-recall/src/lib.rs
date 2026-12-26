//! Finds the events of one scope that match a query, for callers who may see
//! them. See `docs/decisions/0007-text-search.md`.

mod beliefs;
mod episodes;
mod facts;
mod merge;

use std::collections::BTreeMap;
use std::sync::Arc;

use anvay_core::{Action, Modality, Principal, ScopePath, Timestamp};
use anvay_index::{TextIndex, Unavailable};
use anvay_storage::{Event, Identity, Store, StoreError, UnitVector, VectorSet};
use thiserror::Error;
use uuid::Uuid;

pub use self::beliefs::FoundBelief;
pub use self::episodes::FoundEpisode;
pub use self::facts::FoundFact;

/// Candidates fetched beyond the limit, in case some have changed since.
const SPARE: usize = 20;

#[derive(Debug, Error)]
pub enum RecallError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Unavailable(#[from] Unavailable),
}

/// What is known about the meaning of a query.
#[derive(Clone, Copy)]
pub enum Meaning<'a> {
    /// No embedding provider is configured.
    Off,
    /// The provider did not answer, so only the words count.
    Unavailable,
    Vector {
        set: &'a VectorSet,
        query: &'a UnitVector,
        minimum: f32,
    },
}

#[derive(Clone, Copy)]
pub struct Question<'a> {
    pub text: &'a str,
    pub meaning: Meaning<'a>,
    /// The most events to return.
    pub limit: usize,
    /// The most facts to return.
    pub facts: usize,
    /// The most beliefs to return.
    pub beliefs: usize,
    /// The most episodes to return.
    pub episodes: usize,
    /// What the answer is for, with names as a [`anvay_core::Topic`] writes them. Beliefs
    /// that hold only in other campaigns are left out.
    pub campaign: &'a BTreeMap<String, String>,
}

static EVERYWHERE: BTreeMap<String, String> = BTreeMap::new();

impl<'a> Question<'a> {
    /// Asks for nothing yet. Set the limits of what is wanted.
    #[must_use]
    pub fn new(text: &'a str) -> Self {
        let campaign = &EVERYWHERE;
        Self { text, meaning: Meaning::Off, limit: 0, facts: 0, beliefs: 0, episodes: 0, campaign }
    }
}

/// How far the search by meaning went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Semantic {
    Off,
    Complete,
    /// Some events of the scope have no vector yet, or never will.
    Partial,
    Unavailable,
}

/// Possible results, not yet read from the store. Nothing here may reach a
/// caller except through [`Recall::deliver`].
pub struct Candidates {
    scope: ScopePath,
    /// Event IDs with the change that the searches last saw.
    hits: Vec<(Uuid, u64)>,
    limit: usize,
    up_to_date: bool,
    semantic: Semantic,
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
// Each says something different that a caller may have to know.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pack {
    pub events: Vec<Found>,
    /// One for each value that is valid and known now.
    pub facts: Vec<FoundFact>,
    /// Facts that match may have been left out: for the limit, the text budget, or
    /// because too much would have to be read.
    pub more_facts: bool,
    /// The best matches, and of these the ones with the clearest votes first.
    pub beliefs: Vec<FoundBelief>,
    /// Beliefs that match may have been left out, for the same reasons as facts.
    pub more_beliefs: bool,
    /// Beliefs that match were left out, since they hold in other campaigns.
    pub other_campaigns: bool,
    /// Of the events that were found, in their order.
    pub episodes: Vec<FoundEpisode>,
    /// False if the scope has events that the search could not see yet.
    pub up_to_date: bool,
    pub semantic: Semantic,
}

/// What each scope returned, or nothing if the caller may not recall it.
pub type Packs = Vec<(ScopePath, Option<Pack>)>;

fn permitted<T>(result: Result<T, RecallError>) -> Result<Option<T>, RecallError> {
    match result {
        Err(RecallError::Store(StoreError::Denied)) => Ok(None),
        other => other.map(Some),
    }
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

    /// Finds events of exactly this scope that have any word of the question, or
    /// are close to its meaning.
    ///
    /// # Errors
    /// Returns [`StoreError::Denied`] unless the caller may recall the scope,
    /// and [`Unavailable`] while no complete index exists.
    pub fn search(
        &self, identity: &Identity, scope: &ScopePath, question: &Question<'_>,
        clock: impl FnOnce() -> Timestamp,
    ) -> Result<Candidates, RecallError> {
        self.store.check_access(identity, scope, Action::Recall, clock)?;
        let Question { text, meaning, limit, episodes, .. } = *question;
        // Episodes are those of the events found, also if nobody asked for these.
        let limit = if limit == 0 { episodes } else { limit };
        let semantic = match meaning {
            Meaning::Off => Semantic::Off,
            Meaning::Unavailable => Semantic::Unavailable,
            Meaning::Vector { .. } => Semantic::Complete,
        };
        let mut candidates = Candidates {
            scope: scope.clone(),
            hits: Vec::new(),
            limit,
            up_to_date: true,
            semantic,
        };
        if limit == 0 {
            // Nothing is missing from what was asked for.
            if semantic == Semantic::Unavailable {
                candidates.semantic = Semantic::Complete;
            }
            return Ok(candidates);
        }
        let tenant = identity.tenant();
        // Read before the search, which may already see more than this.
        let position = self.index.position(tenant).ok_or(Unavailable)?;
        candidates.up_to_date = !self.store.scope_changed_after(tenant, scope, position)?;
        let hits = self.index.search(tenant, scope, text, limit + SPARE)?;
        let hits = hits.into_iter().map(|hit| (hit.event_id, hit.revision)).collect();
        let mut near = Vec::new();
        if let Meaning::Vector { set, query, minimum } = meaning {
            let found = self.near(tenant, scope, set, query, limit + SPARE, minimum);
            (near, candidates.semantic) = match found {
                Err(error) if error.is_damage() => {
                    tracing::error!(%error, "the vectors cannot be read, so only words count");
                    (Vec::new(), Semantic::Unavailable)
                }
                found => found?,
            };
        }
        candidates.hits = merge::merge([hits, near]);
        Ok(candidates)
    }

    fn near(
        &self, tenant: Uuid, scope: &ScopePath, set: &VectorSet, query: &UnitVector, limit: usize,
        minimum: f32,
    ) -> Result<(Vec<(Uuid, u64)>, Semantic), StoreError> {
        // Read before the search, which may already see more than this.
        let position = self.store.vector_position(set, tenant)?;
        let behind = self.store.scope_changed_after(tenant, scope, position)?;
        let nearest = self.store.nearest(set, tenant, scope, query, limit, minimum)?;
        let mut near = Vec::with_capacity(nearest.found.len());
        let mut partial = behind || nearest.skipped;
        for hit in nearest.found {
            // If its content has changed, its old meaning says nothing, and it has no
            // new one here. This is no sign that the text index is behind.
            match self.store.event_revision(tenant, hit.event_id) {
                Ok(now) if now == Some(hit.sequence) => near.push((hit.event_id, hit.sequence)),
                Ok(now) => partial |= now.is_some(),
                // One damaged event must not hide the others.
                Err(error) if error.is_damage() => partial = true,
                Err(error) => return Err(error),
            }
        }
        Ok((near, if partial { Semantic::Partial } else { Semantic::Complete }))
    }

    /// Asks several scopes the same question. Each comes with whether it was
    /// permitted so far, and is denied if that ends before its delivery. Every
    /// scope gets an equal share of the text budget, whether it uses it or not.
    ///
    /// # Errors
    /// Fails if any scope cannot be searched, but not if it is denied.
    pub fn each(
        &self, identity: &Identity, scopes: Vec<(ScopePath, bool)>, question: &Question<'_>,
        text_budget: usize, clock: impl Fn() -> Timestamp,
    ) -> Result<Packs, RecallError> {
        let share = text_budget / scopes.len().max(1);
        let mut packs = Vec::with_capacity(scopes.len());
        for (scope, allowed) in scopes {
            let pack = if allowed {
                let found = self.search(identity, &scope, question, &clock);
                permitted(found.and_then(|found| {
                    let beliefs = self.beliefs(identity, &scope, question, share / 4, &clock)?;
                    // Before events, as they are short and never cut.
                    // Kept free, since only the events tell which episodes there are.
                    let aside = if question.episodes > 0 { share / 8 } else { 0 };
                    let left = share - beliefs.bytes - aside;
                    let most = if question.limit == 0 { left } else { share / 2 };
                    let facts = self.facts(identity, &scope, question, most, &clock)?;
                    let left = left - facts.bytes;
                    let mut pack = self.deliver(identity, found, left, &clock)?;
                    pack.episodes =
                        self.episodes(identity, &scope, question, &pack.events, aside, &clock)?;
                    if question.limit == 0 {
                        pack.events.clear();
                    }
                    pack.up_to_date &= facts.up_to_date && beliefs.up_to_date;
                    pack.more_facts = facts.more;
                    pack.facts = facts.found;
                    pack.more_beliefs = beliefs.more;
                    pack.other_campaigns = beliefs.elsewhere;
                    pack.beliefs = beliefs.found;
                    Ok(pack)
                }))?
            } else {
                None
            };
            packs.push((scope, pack));
        }
        Ok(packs)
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
        let Candidates { scope, hits, limit, mut up_to_date, semantic } = candidates;
        let expected = hits.len().min(limit);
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
        Ok(Pack {
            events,
            facts: Vec::new(),
            more_facts: false,
            beliefs: Vec::new(),
            more_beliefs: false,
            other_campaigns: false,
            episodes: Vec::new(),
            up_to_date,
            semantic,
        })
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

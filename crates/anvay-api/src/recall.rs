//! Recall of one scope, and of several with one query.

mod body;
mod reply;

use std::sync::Arc;
use std::time::Duration;

use anvay_core::{Action, ScopePath};
use anvay_recall::{Meaning, Packs, Question};
use anvay_storage::{Identity, StoreError, UnitVector};
use anvay_worker::now;
use axum::extract::{Request, State};
use axum::http::header::CONTENT_TYPE;
use axum::response::IntoResponse;
use tokio::task::spawn_blocking;
use tokio::time::timeout;

use self::body::{Ask, parse, parse_batch};
use self::reply::{render, render_batch};
use crate::AppState;
use crate::auth::Caller;
use crate::error::ApiError;
use crate::events::{is_json, read_body};

/// More than one event takes besides its text, with 16 labels.
const EVENT_BYTES: usize = 10 * 1024;
/// More than one fact takes besides its text, with 16 sources and a reason.
const FACT_BYTES: usize = 4 * 1024;
/// The same for a belief, with its names and 32 sources, and for an episode. Neither has
/// characters that grow sixfold.
const BELIEF_BYTES: usize = 4 * 1024;
const EPISODE_BYTES: usize = 1024;
/// Recalls are short, and callers would rather have a refusal than a late answer.
const SLOT_TIMEOUT: Duration = Duration::from_secs(5);
/// After this, a recall goes on without the query's meaning.
const EMBEDDING_TIMEOUT: Duration = Duration::from_millis(800);

/// A share of the reply memory this large keeps one caller to 32 calls to the
/// provider at once.
const LEAST_REPLY: usize = 1024 * 1024;

/// More than the reply takes. Text can grow sixfold as JSON.
fn reply_bytes(ask: &Ask, scopes: usize) -> usize {
    // A fact has its text twice: in one line and in parts.
    let text = 2 * ask.budgets.max_text_bytes;
    let events = (ask.events() + 1) * EVENT_BYTES;
    let facts = ask.facts() * FACT_BYTES;
    let beliefs = ask.beliefs() * BELIEF_BYTES;
    let episodes = ask.episodes() * EPISODE_BYTES;
    let most = 6 * (text + scopes * (events + facts + beliefs + episodes));
    most.max(LEAST_REPLY)
}

/// The vector of a query, or why there is none.
enum Embedded {
    Off,
    Failed,
    Vector(UnitVector),
}

async fn embed(state: &AppState, ask: &Ask) -> Embedded {
    let Some(embeddings) = &state.embeddings else { return Embedded::Off };
    if ask.events() == 0 && ask.episodes() == 0 {
        // Nothing is searched, so the query need not leave this machine.
        return Embedded::Failed;
    }
    match embeddings.query(&ask.query, EMBEDDING_TIMEOUT).await {
        Ok(vector) => Embedded::Vector(vector),
        Err(error) => {
            tracing::warn!(%error, "a recall goes on without the meaning of its query");
            Embedded::Failed
        }
    }
}

/// Which of the scopes the caller may recall. Nobody else learns of a query, and
/// that includes the embedding provider.
async fn check(
    state: &AppState, identity: &Identity, scopes: Vec<ScopePath>,
) -> Result<Vec<(ScopePath, bool)>, ApiError> {
    let caller = identity.clone();
    let checked = state.storage(move |store| {
        let check =
            |scope: ScopePath| match store.check_access(&caller, &scope, Action::Recall, now) {
                Ok(()) => Ok((scope, true)),
                Err(StoreError::Denied) => Ok((scope, false)),
                Err(error) => Err(error),
            };
        scopes.into_iter().map(check).collect::<Result<Vec<_>, _>>()
    });
    let checked = checked.await?;
    if checked.iter().any(|(_, allowed)| *allowed) {
        Ok(checked)
    } else {
        Err(ApiError::forbidden())
    }
}

async fn answer(
    state: AppState, identity: Identity, scopes: Vec<ScopePath>, ask: Ask,
    render: impl FnOnce(Packs, &Ask) -> Result<Vec<u8>, ApiError> + Send + 'static,
) -> Result<impl IntoResponse, ApiError> {
    let scopes = check(&state, &identity, scopes).await?;
    // First, since this also limits how many calls to the provider one caller has
    // open at once.
    let reserved = state.replies.reserve(&identity, reply_bytes(&ask, scopes.len())).await?;
    let embedded = embed(&state, &ask).await;
    let slot = timeout(SLOT_TIMEOUT, Arc::clone(&state.recalls).acquire_owned())
        .await
        .map_err(|_| ApiError::busy())?
        .map_err(|_| ApiError::unavailable())?;
    let reply = spawn_blocking(move || {
        // Held while it runs, even if the client has given up.
        let _slot = slot;
        let meaning = match (&embedded, &state.embeddings) {
            (Embedded::Vector(query), Some(embeddings)) => Meaning::Vector {
                set: embeddings.set(),
                query,
                minimum: embeddings.minimum_similarity(),
            },
            (Embedded::Failed, _) => Meaning::Unavailable,
            _ => Meaning::Off,
        };
        let question = Question {
            text: &ask.query,
            meaning,
            limit: ask.events(),
            facts: ask.facts(),
            beliefs: ask.beliefs(),
            episodes: ask.episodes(),
            campaign: &ask.campaign,
        };
        let budget = ask.budgets.max_text_bytes;
        render(state.recall.each(&identity, scopes, &question, budget, now)?, &ask)
    })
    .await
    .map_err(|_| ApiError::unavailable())??;
    Ok(([(CONTENT_TYPE, "application/json")], reserved.hold(reply)))
}

pub async fn recall(
    State(state): State<AppState>, Caller(identity): Caller, request: Request,
) -> Result<impl IntoResponse, ApiError> {
    if !is_json(request.headers()) {
        return Err(ApiError::not_json());
    }
    let (scope, ask) = parse(&read_body(request).await?)?;
    answer(state, identity, vec![scope], ask, |packs, ask| {
        let pack = packs.into_iter().next().and_then(|(_, pack)| pack);
        render(&pack.ok_or_else(ApiError::forbidden)?, &ask.include)
    })
    .await
}

pub async fn recall_batch(
    State(state): State<AppState>, Caller(identity): Caller, request: Request,
) -> Result<impl IntoResponse, ApiError> {
    if !is_json(request.headers()) {
        return Err(ApiError::not_json());
    }
    let (scopes, ask) = parse_batch(&read_body(request).await?)?;
    answer(state, identity, scopes, ask, |packs, ask| {
        // As if all had been denied from the start.
        if packs.iter().all(|(_, pack)| pack.is_none()) {
            return Err(ApiError::forbidden());
        }
        render_batch(&packs, &ask.include)
    })
    .await
}

//! Recall of one scope, and of several with one query.

mod body;
mod reply;

use std::sync::Arc;
use std::time::Duration;

use anvay_core::{Action, ScopePath};
use anvay_recall::{Meaning, Pack, Question, Recall, RecallError};
use anvay_storage::{Identity, StoreError, UnitVector};
use anvay_worker::now;
use axum::extract::{Request, State};
use axum::http::header::CONTENT_TYPE;
use axum::response::IntoResponse;
use tokio::task::spawn_blocking;
use tokio::time::timeout;

use self::body::{Ask, MAX_BATCH_EVENTS, MAX_TEXT_BYTES, parse, parse_batch};
use self::reply::{render, render_batch};
use crate::AppState;
use crate::auth::Caller;
use crate::error::ApiError;
use crate::events::{is_json, read_body};

/// More than one event takes besides its text, with 16 labels.
const EVENT_BYTES: usize = 10 * 1024;
/// More than any reply takes. Text can grow sixfold as JSON.
const MAX_REPLY: usize = 6 * (MAX_TEXT_BYTES + MAX_BATCH_EVENTS * EVENT_BYTES);
/// Recalls are short, and callers would rather have a refusal than a late answer.
const SLOT_TIMEOUT: Duration = Duration::from_secs(5);
/// After this, a recall goes on without the query's meaning.
const EMBEDDING_TIMEOUT: Duration = Duration::from_millis(800);

type Packs = Vec<(ScopePath, Option<Pack>)>;

/// The vector of a query, or why there is none.
enum Embedded {
    Off,
    Failed,
    Vector(UnitVector),
}

async fn embed(state: &AppState, ask: &Ask) -> Embedded {
    let Some(embeddings) = &state.embeddings else { return Embedded::Off };
    match embeddings.query(&ask.query, EMBEDDING_TIMEOUT).await {
        Ok(vector) => Embedded::Vector(vector),
        Err(error) => {
            tracing::warn!(%error, "a recall goes on without the meaning of its query");
            Embedded::Failed
        }
    }
}

/// `None` stands for a scope that the caller may not recall.
fn permitted<T>(result: Result<T, RecallError>) -> Result<Option<T>, RecallError> {
    match result {
        Err(RecallError::Store(StoreError::Denied)) => Ok(None),
        other => other.map(Some),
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

/// Every scope gets an equal share of the text budget, whether it uses it or not.
fn search(
    recall: &Recall, identity: &Identity, scopes: Vec<(ScopePath, bool)>, ask: &Ask,
    meaning: Meaning<'_>,
) -> Result<Packs, RecallError> {
    let share = ask.budgets.max_text_bytes / scopes.len().max(1);
    let question = Question { text: &ask.query, meaning, limit: ask.events() };
    let mut packs = Vec::with_capacity(scopes.len());
    for (scope, allowed) in scopes {
        let pack = if allowed {
            let found = recall.search(identity, &scope, &question, now);
            permitted(found.and_then(|found| recall.deliver(identity, found, share, now)))?
        } else {
            None
        };
        packs.push((scope, pack));
    }
    Ok(packs)
}

async fn answer(
    state: AppState, identity: Identity, scopes: Vec<ScopePath>, ask: Ask,
    render: impl FnOnce(Packs, &Ask) -> Result<Vec<u8>, ApiError> + Send + 'static,
) -> Result<impl IntoResponse, ApiError> {
    let scopes = check(&state, &identity, scopes).await?;
    let embedded = embed(&state, &ask).await;
    let reserved = state.replies.reserve(&identity, MAX_REPLY).await?;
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
        render(search(&state.recall, &identity, scopes, &ask, meaning)?, &ask)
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

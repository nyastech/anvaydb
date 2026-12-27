//! Suggesting how a review in plain words could be captured as a structured one.

use std::collections::BTreeMap;
use std::time::Duration;

use anvay_core::{Decision, Modality};
use anvay_embedding::{Suggestion, Suggestions};
use anvay_storage::{Identity, Store, StoreError};
use anvay_worker::now;
use axum::extract::rejection::PathRejection;
use axum::extract::{FromRequestParts, Path, Request, State};
use axum::http::header::CONTENT_TYPE;
use axum::http::request::Parts;
use axum::response::IntoResponse;
use serde::{Deserialize, Serialize};
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Caller;
use crate::error::ApiError;
use crate::events::skip_body;
use crate::jobs::event_id;
use crate::limits::Limits;
use crate::replies::Replies;

/// Calls to the model at once, and those of one caller. They can take long and cost money.
const MAX_CALLS: usize = 8;
const MAX_CALLS_OF_CALLER: usize = 2;
/// For all that comes before the model. With the 50 seconds that the model may have at most, it
/// must end before the request does.
const PATIENCE: Duration = Duration::from_secs(5);
/// The most that a reply needs besides the name of the model: 8 times a subject and 8 names
/// with their values of 256 bytes, which may double when written as JSON, and a quote of
/// 1,024, which may take six times as much.
const MAX_REPLY: usize = 128 * 1024;

/// Places for calls to the model, shared fairly as the memory for replies is. Each call
/// takes one.
pub fn places() -> Replies {
    let limits = Limits {
        reply_bytes: MAX_CALLS,
        caller_reply_bytes: MAX_CALLS_OF_CALLER,
        ..Limits::default()
    };
    Replies::new(limits)
}

#[derive(Serialize)]
struct SuggestionBody<'a> {
    subject: &'a str,
    decision: Decision,
    campaign: &'a BTreeMap<String, String>,
    quote: &'a str,
    start: usize,
    end: usize,
}

#[derive(Serialize)]
struct SuggestionsBody<'a> {
    event_id: Uuid,
    model: &'a str,
    suggestions: Vec<SuggestionBody<'a>>,
    left_out: usize,
    truncated: bool,
}

/// The part of an event's content that says whether it is a text.
#[derive(Deserialize)]
struct Words {
    kind: String,
    #[serde(default)]
    text: String,
}

/// The text of an event that may hold a review in plain words, or why the caller gets none.
fn text(
    store: &Store, identity: &Identity, event_id: Uuid,
) -> Result<Result<String, ApiError>, StoreError> {
    let Some(event) = store.event_text_to_capture(identity, event_id, now)? else {
        return Ok(Err(ApiError::not_found()));
    };
    if event.request.modality != Modality::Feedback {
        return Ok(Err(ApiError::nothing_to_suggest()));
    }
    let words: Option<Words> = serde_json::from_str(event.request.content.get()).ok();
    let words = words.filter(|words| words.kind == "text");
    Ok(words.map(|words| words.text).ok_or_else(ApiError::nothing_to_suggest))
}

fn body(suggestion: &Suggestion) -> SuggestionBody<'_> {
    SuggestionBody {
        subject: &suggestion.topic.subject,
        decision: suggestion.decision,
        campaign: &suggestion.topic.campaign,
        quote: &suggestion.quote,
        start: suggestion.start,
        end: suggestion.end,
    }
}

/// The verified caller, and until when the model must be asked. Finding out who calls can take
/// long too, as when the disk is slow, so the time begins before that.
pub struct Timed {
    identity: Identity,
    until: Instant,
}

impl FromRequestParts<AppState> for Timed {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts, state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let until = Instant::now() + PATIENCE;
        let caller = timeout_at(until, Caller::from_request_parts(parts, state)).await;
        let Caller(identity) = caller.map_err(|_| ApiError::busy())??;
        Ok(Self { identity, until })
    }
}

pub async fn suggest(
    State(state): State<AppState>, Timed { identity, until }: Timed,
    path: Result<Path<String>, PathRejection>, request: Request,
) -> Result<impl IntoResponse, ApiError> {
    let suggester = state.suggester.as_ref().ok_or_else(ApiError::suggestions_off)?;
    let id = event_id(path)?;
    let most = MAX_REPLY + 6 * suggester.model().len();
    timeout_at(until, skip_body(request)).await.map_err(|_| ApiError::body_timeout())??;
    // Before the event is read, so that waiting requests hold no text, and before the model
    // is paid. The place comes first, so that they hold no memory for replies either.
    let caller = identity.clone();
    let (_place, reserved, sent) = timeout_at(until, async {
        let place = state.suggestions.reserve(&identity, 1).await?;
        let reserved = state.replies.reserve(&identity, most).await?;
        let sent = state.storage(move |store| text(store, &caller, id)).await??;
        Ok::<_, ApiError>((place, reserved, sent))
    })
    .await
    .map_err(|_| ApiError::busy())??;
    let answer = suggester.suggest(&sent).await.map_err(|error| {
        tracing::warn!(%error, "no reviews could be suggested");
        ApiError::model_failed()
    });
    // It may have been erased, or access revoked, while the model had it. That comes first,
    // since it says more than that the model failed too.
    if state.storage(move |store| text(store, &identity, id)).await?? != sent {
        return Err(ApiError::not_found());
    }
    let Suggestions { proposals, truncated } = answer?;
    let body = SuggestionsBody {
        event_id: id,
        model: suggester.model(),
        suggestions: proposals.suggestions.iter().map(body).collect(),
        left_out: proposals.left_out,
        truncated,
    };
    let body = serde_json::to_vec(&body).map_err(|_| ApiError::unavailable())?;
    Ok(([(CONTENT_TYPE, "application/json")], reserved.hold(body)))
}

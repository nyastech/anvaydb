use std::sync::Arc;
use std::time::Duration;

use anvay_core::{
    CaptureRequest, Content, InvalidInput, Modality, Principal, Review, ScopePath, Timestamp,
    not_null,
};
use anvay_storage::EventText;
use anvay_worker::now;
use axum::Json;
use axum::body::{Bytes, to_bytes};
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{FromRequest, Path, Query, Request, State};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{Value, json};
use tokio::sync::OwnedSemaphorePermit;
use tokio::task::spawn_blocking;
use tokio::time::timeout;
use uuid::Uuid;

use crate::auth::Caller;
use crate::containers::{self, MAX_CONTAINERS};
use crate::error::ApiError;
use crate::jobs::event_id;
use crate::object::Object;
use crate::{AppState, numbers};

/// More than any event takes. Numbers can be stored almost four times as long as
/// they were sent (`1e15`), and a lookup adds only names and times.
const MAX_EVENT_REPLY: usize = 4 * crate::MAX_BODY_BYTES + 64 * 1024;

/// A stalled upload must not keep its capture slot.
const BODY_TIMEOUT: Duration = Duration::from_secs(10);

/// Longer than one round of stalled uploads, but a backlog must not grow.
const SLOT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Wait {
    Captured,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureQuery {
    /// Capture always waits for durability, so this only validates the value.
    #[serde(rename = "wait")]
    _wait: Option<Wait>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Context {
    observed_at: String,
    #[serde(default)]
    labels: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CaptureBody {
    scope: ScopePath,
    modality: Modality,
    content: Object<Content>,
    context: Object<Context>,
    #[serde(default, deserialize_with = "not_null")]
    idempotency_key: Option<String>,
}

fn parse(bytes: &[u8]) -> Result<CaptureRequest, ApiError> {
    // Before decoding, which is what uses the memory.
    if containers::count(bytes) > MAX_CONTAINERS {
        let limit = format!("a body may hold at most {MAX_CONTAINERS} objects and arrays");
        return Err(ApiError::invalid(limit));
    }
    // serde's message can quote the input, so only the position is returned.
    let Object(body): Object<CaptureBody> = serde_json::from_slice(bytes).map_err(|error| {
        let (line, column) = (error.line(), error.column());
        ApiError::invalid(format!("body does not match the schema at line {line} column {column}"))
    })?;
    if !numbers::all_exact(bytes) {
        return Err(ApiError::invalid("a number cannot be stored exactly; send it as a string"));
    }
    let context = body.context.0;
    let observed_at = Timestamp::parse_rfc3339(&context.observed_at)
        .map_err(|error| ApiError::invalid(error.to_string()))?;
    Ok(CaptureRequest {
        scope: body.scope,
        modality: body.modality,
        content: body.content.0,
        observed_at,
        labels: context.labels,
        idempotency_key: body.idempotency_key,
    })
}

pub fn is_json(headers: &HeaderMap) -> bool {
    let value = headers.get(CONTENT_TYPE).and_then(|value| value.to_str().ok());
    // Parameters such as a charset may follow. JSON is always UTF-8.
    let kind = value.and_then(|value| value.split(';').next());
    kind.is_some_and(|kind| kind.trim().eq_ignore_ascii_case("application/json"))
}

pub async fn read_body(request: Request) -> Result<Bytes, ApiError> {
    let body = timeout(BODY_TIMEOUT, Bytes::from_request(request, &()))
        .await
        .map_err(|_| ApiError::body_timeout())?;
    body.map_err(|rejection| match rejection.status() {
        StatusCode::PAYLOAD_TOO_LARGE => ApiError::too_large(),
        _ => ApiError::invalid("body could not be read"),
    })
}

/// Reads the body of a request that needs none. If some of it is left, the server does not
/// notice that the client has gone, and works on for nobody.
pub async fn skip_body(request: Request) -> Result<(), ApiError> {
    const MOST: usize = 1024;
    timeout(BODY_TIMEOUT, to_bytes(request.into_body(), MOST))
        .await
        .map_err(|_| ApiError::body_timeout())?
        .map_err(|_| ApiError::too_large())?;
    Ok(())
}

/// Writes wait for each other, so only some may take up storage calls.
pub async fn write_slot(state: &AppState) -> Result<OwnedSemaphorePermit, ApiError> {
    timeout(SLOT_TIMEOUT, Arc::clone(&state.captures).acquire_owned())
        .await
        .map_err(|_| ApiError::busy())?
        .map_err(|_| ApiError::unavailable())
}

/// What became of the review in an event, if it has one. `counted` says whether a usable
/// one has a vote that can count.
fn said_of(
    read: Result<Option<Review>, InvalidInput>, request: &CaptureRequest, counted: bool,
) -> Value {
    match read {
        Ok(None) => Value::Null,
        Ok(Some(_)) if !counted => {
            let reason = "it was stored earlier, and has no vote that can count";
            json!({ "counts": false, "reason": reason })
        }
        Ok(Some(review)) => {
            json!({ "counts": true, "belief_id": review.topic.id(&request.scope) })
        }
        Err(reason) => json!({ "counts": false, "reason": reason.to_string() }),
    }
}

pub async fn capture(
    State(state): State<AppState>, Caller(identity): Caller,
    query: Result<Query<CaptureQuery>, QueryRejection>, request: Request,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    query.map_err(|_| ApiError::invalid("wait must be captured"))?;
    if !is_json(request.headers()) {
        return Err(ApiError::not_json());
    }
    let slot = write_slot(&state).await?;
    let bytes = read_body(request).await?;
    // Parsing a large body takes long enough to hold up other requests. The slot
    // goes along, so a disconnected client cannot free it early.
    let (slot, request) =
        spawn_blocking(move || (slot, parse(&bytes))).await.map_err(|_| ApiError::unavailable())?;
    let request = request?;
    let (captured, said) = state
        .storage(move |store| {
            // Held with the payload, even if the client disconnects.
            let _slot = slot;
            let review = Review::read(&request, identity.principal());
            let captured = store.capture(&identity, &request, now)?;
            Ok((captured, said_of(review, &request, captured.counted)))
        })
        .await?;
    let body = json!({
        "event_id": captured.event_id,
        "status": "captured",
        "replayed": captured.replayed,
        "review": said,
    });
    Ok((StatusCode::ACCEPTED, Json(body)))
}

#[derive(Serialize)]
struct EventContext<'a> {
    observed_at: String,
    labels: &'a [String],
}

#[derive(Serialize)]
struct EventBody<'a> {
    id: Uuid,
    scope: &'a ScopePath,
    actor: &'a Principal,
    modality: Modality,
    content: &'a RawValue,
    context: EventContext<'a>,
    recorded_at: String,
}

/// The event as JSON text, with its content exactly as stored.
fn render(event: &EventText) -> Result<Vec<u8>, ApiError> {
    let time = |value: Timestamp| value.to_rfc3339().map_err(|_| ApiError::unavailable());
    let request = &event.request;
    let body = EventBody {
        id: event.event_id,
        scope: &request.scope,
        actor: &event.actor,
        modality: request.modality,
        content: &request.content,
        context: EventContext { observed_at: time(request.observed_at)?, labels: &request.labels },
        recorded_at: time(event.recorded_at)?,
    };
    serde_json::to_vec(&body).map_err(|_| ApiError::unavailable())
}

pub async fn lookup(
    State(state): State<AppState>, Caller(identity): Caller,
    path: Result<Path<String>, PathRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let event_id = event_id(path)?;
    let reserved = state.replies.reserve(&identity, MAX_EVENT_REPLY).await?;
    let slot = Arc::clone(&state.lookups).acquire_owned();
    let slot = slot.await.map_err(|_| ApiError::unavailable())?;
    // Rendered there too, because a large event would hold up other requests.
    let event = state
        .storage(move |store| {
            // Held while read, even if the client disconnects.
            let _slot = slot;
            Ok(store.event_text(&identity, event_id, now)?.as_ref().map(render))
        })
        .await?
        .ok_or_else(ApiError::not_found)??;
    Ok(([(CONTENT_TYPE, "application/json")], reserved.hold(event)))
}

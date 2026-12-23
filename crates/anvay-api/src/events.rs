use std::sync::Arc;
use std::time::Duration;

use anvay_core::{CaptureRequest, Content, Modality, ScopePath, Timestamp, not_null};
use anvay_storage::Event;
use axum::Json;
use axum::body::Bytes;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{FromRequest, Path, Query, Request, State};
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::timeout;
use uuid::Uuid;

use crate::auth::{Caller, now};
use crate::error::ApiError;
use crate::object::Object;
use crate::{AppState, numbers};

/// A stalled upload must not keep its capture slot.
const BODY_TIMEOUT: Duration = Duration::from_secs(10);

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

async fn read_body(request: Request) -> Result<Bytes, ApiError> {
    let body = timeout(BODY_TIMEOUT, Bytes::from_request(request, &()))
        .await
        .map_err(|_| ApiError::body_timeout())?;
    body.map_err(|rejection| match rejection.status() {
        StatusCode::PAYLOAD_TOO_LARGE => ApiError::too_large(),
        _ => ApiError::invalid("body could not be read"),
    })
}

pub async fn capture(
    State(state): State<AppState>, Caller(identity): Caller,
    query: Result<Query<CaptureQuery>, QueryRejection>, request: Request,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    query.map_err(|_| ApiError::invalid("wait must be captured"))?;
    let slot =
        Arc::clone(&state.captures).acquire_owned().await.map_err(|_| ApiError::unavailable())?;
    let request = parse(&read_body(request).await?)?;
    let captured = state
        .storage(move |store| {
            // Held with the payload, even if the client disconnects.
            let _slot = slot;
            store.capture(&identity, &request, now)
        })
        .await?;
    let body = json!({
        "event_id": captured.event_id,
        "status": "captured",
        "replayed": captured.replayed,
    });
    Ok((StatusCode::ACCEPTED, Json(body)))
}

fn render(event: Event) -> Result<Value, ApiError> {
    let time = |value: Timestamp| value.to_rfc3339().map_err(|_| ApiError::unavailable());
    let request = event.request;
    Ok(json!({
        "id": event.event_id,
        "scope": request.scope,
        "actor": event.actor,
        "modality": request.modality,
        "content": request.content,
        "context": { "observed_at": time(request.observed_at)?, "labels": request.labels },
        "recorded_at": time(event.recorded_at)?,
    }))
}

pub async fn lookup(
    State(state): State<AppState>, Caller(identity): Caller,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<Value>, ApiError> {
    // Not an ID, so no such event. That includes a path that is not UTF-8.
    let Path(event_id) = path.map_err(|_| ApiError::not_found())?;
    let event_id = Uuid::parse_str(&event_id).map_err(|_| ApiError::not_found())?;
    let event = state.storage(move |store| store.event(&identity, event_id, now())).await?;
    event.map_or_else(|| Err(ApiError::not_found()), |event| render(event).map(Json))
}

//! Erasing events, and how far that is.

use anvay_core::ScopePath;
use anvay_storage::{Erased, Erasure, ErasureState};
use anvay_worker::now;
use axum::Json;
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Caller;
use crate::error::ApiError;
use crate::events::write_slot;
use crate::facts::read;
use crate::jobs::{event_id, time};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EraseBody {
    scope: ScopePath,
    event_ids: Vec<Uuid>,
}

pub async fn erase(
    State(state): State<AppState>, Caller(identity): Caller, request: Request,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let EraseBody { scope, event_ids } = read(request).await?;
    let slot = write_slot(&state).await?;
    let erased = state
        .storage(move |store| {
            // Held by the call itself, even if the client disconnects.
            let _slot = slot;
            store.erase_events(&identity, &scope, &event_ids, now)
        })
        .await?;
    let Erased { erasures, erased, not_found } = erased;
    let body = json!({ "erasures": erasures, "erased": erased, "not_found": not_found });
    Ok((StatusCode::ACCEPTED, Json(body)))
}

/// `pending` tells that the erasure is not yet stored outside this server, where a restore
/// needs it.
fn describe(id: Uuid, erasure: &Erasure, pending: bool) -> Result<Value, ApiError> {
    let (status, completed_at) = match erasure.state {
        ErasureState::Complete { .. } if pending => ("recording", None),
        ErasureState::Hidden { .. } | ErasureState::Purged { .. } => ("purging", None),
        ErasureState::Complete { at } => ("complete", Some(time(at)?)),
    };
    Ok(json!({
        "erasure_id": id,
        "scope": erasure.scope,
        "actor": erasure.actor,
        "events": erasure.events(),
        "status": status,
        "requested_at": time(erasure.requested_at)?,
        "completed_at": completed_at,
    }))
}

pub async fn status(
    State(state): State<AppState>, Caller(identity): Caller,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<Value>, ApiError> {
    let id = event_id(path)?;
    let found = state.storage(move |store| {
        let Some(erasure) = store.erasure(&identity, id, now)? else { return Ok(None) };
        let pending = store.is_pending(erasure.control_sequence)?;
        Ok(Some((erasure, pending)))
    });
    let (erasure, pending) = found.await?.ok_or_else(ApiError::not_found)?;
    describe(id, &erasure, pending).map(Json)
}

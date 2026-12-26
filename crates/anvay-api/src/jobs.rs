use std::sync::Arc;

use anvay_core::{ScopePath, Timestamp};
use anvay_storage::{Job, JobState};
use anvay_worker::now;
use axum::Json;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Caller;
use crate::error::ApiError;

const PAGE: usize = 100;

pub fn time(value: Timestamp) -> Result<String, ApiError> {
    value.to_rfc3339().map_err(|_| ApiError::unavailable())
}

/// Not an ID, so nothing has it. That includes a path that is not UTF-8.
pub fn event_id(path: Result<Path<String>, PathRejection>) -> Result<Uuid, ApiError> {
    let Path(id) = path.map_err(|_| ApiError::not_found())?;
    Uuid::parse_str(&id).map_err(|_| ApiError::not_found())
}

fn describe(event_id: Uuid, job: &Job, indexed: bool) -> Result<Value, ApiError> {
    let (status, next) = match job.state {
        // An attempt was made and failed, so this is a retry.
        JobState::Pending { due } if job.error.is_some() => ("retrying", Some(due)),
        JobState::Pending { .. } => ("captured", None),
        JobState::Leased { .. } => ("processing", None),
        JobState::Done { .. } if indexed => ("indexed", None),
        JobState::Done { .. } => ("processed", None),
        JobState::Failed { .. } => ("failed", None),
        // Its event was removed, so it is as unknown as the event.
        JobState::Cancelled => return Err(ApiError::not_found()),
    };
    Ok(json!({
        "event_id": event_id,
        "status": status,
        "attempts": job.attempts,
        "last_error": job.error,
        "next_attempt_at": next.map(time).transpose()?,
    }))
}

pub async fn status(
    State(state): State<AppState>, Caller(identity): Caller,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<Value>, ApiError> {
    let id = event_id(path)?;
    let index = Arc::clone(&state.index);
    let found = state
        .storage(move |store| {
            let Some(job) = store.job_status(&identity, id, now)? else { return Ok(None) };
            let revision = store.event_revision(identity.tenant(), id)?;
            // The index's position moves only once searches can see the change.
            let indexed = revision
                .zip(index.position(identity.tenant()))
                .is_some_and(|(revision, position)| position >= revision);
            Ok(Some((job, indexed)))
        })
        .await?;
    let (job, indexed) = found.ok_or_else(ApiError::not_found)?;
    describe(id, &job, indexed).map(Json)
}

/// Replays only a failed job. A repeated request gets a 409, since the first
/// one already queued it.
pub async fn replay(
    State(state): State<AppState>, Caller(identity): Caller,
    path: Result<Path<String>, PathRejection>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let id = event_id(path)?;
    let replayed = state.storage(move |store| store.replay_job(&identity, id, now)).await?;
    replayed.ok_or_else(ApiError::not_found)?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "event_id": id, "status": "captured" }))))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FailedQuery {
    scope: ScopePath,
    after: Option<Uuid>,
}

pub async fn failed(
    State(state): State<AppState>, Caller(identity): Caller,
    query: Result<Query<FailedQuery>, QueryRejection>,
) -> Result<Json<Value>, ApiError> {
    let Query(query) =
        query.map_err(|_| ApiError::invalid("scope is required, and after must be an event ID"))?;
    let page = state
        .storage(move |store| store.failed_jobs(&identity, &query.scope, query.after, PAGE, now))
        .await?;
    let next = page.jobs.last().filter(|_| page.more).map(|(id, _)| *id);
    let jobs: Vec<Value> =
        page.jobs.iter().map(|(id, job)| describe(*id, job, false)).collect::<Result<_, _>>()?;
    Ok(Json(json!({ "jobs": jobs, "next_after": next })))
}

//! Looking at what reviewers decided, and making it a policy.

use std::collections::BTreeMap;

use anvay_core::{Cardinality, Claim, Decision, Principal, ScopePath, not_null};
use anvay_storage::{Belief, Promotion, Vote};
use anvay_worker::now;
use axum::Json;
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::response::IntoResponse;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Caller;
use crate::error::ApiError;
use crate::events::write_slot;
use crate::facts::{Period, one, read, span};
use crate::jobs::{event_id, time};
use crate::object::Object;
use crate::unique::UniqueMap;

/// More than any belief takes: 1,000 reviews, each with two actors of 512 bytes.
const BELIEF_REPLY: usize = 3 * 1024 * 1024;

#[derive(Serialize)]
struct VoteBody<'a> {
    event_id: Uuid,
    decision: Decision,
    reviewer: &'a Principal,
    captured_by: &'a Principal,
    decided_at: String,
    counts: bool,
}

#[derive(Serialize)]
struct BeliefBody<'a> {
    id: Uuid,
    scope: &'a ScopePath,
    subject: &'a str,
    campaign: &'a BTreeMap<String, String>,
    decision: Option<Decision>,
    approvals: u32,
    rejections: u32,
    reviews: Vec<VoteBody<'a>>,
    more: bool,
    unreadable: bool,
}

fn vote(vote: &Vote) -> Result<VoteBody<'_>, ApiError> {
    Ok(VoteBody {
        event_id: vote.event_id,
        decision: vote.decision,
        reviewer: &vote.reviewer,
        captured_by: &vote.captured_by,
        decided_at: time(vote.decided_at)?,
        counts: vote.counts,
    })
}

fn render(belief: &Belief) -> Result<Vec<u8>, ApiError> {
    let body = BeliefBody {
        id: belief.belief_id,
        scope: &belief.scope,
        subject: &belief.topic.subject,
        campaign: &belief.topic.campaign,
        decision: belief.decision(),
        approvals: belief.reviewers(Decision::Approve),
        rejections: belief.reviewers(Decision::Reject),
        reviews: belief.votes.iter().map(vote).collect::<Result<_, _>>()?,
        more: belief.more,
        unreadable: belief.unreadable,
    };
    serde_json::to_vec(&body).map_err(|_| ApiError::unavailable())
}

pub async fn lookup(
    State(state): State<AppState>, Caller(identity): Caller,
    path: Result<Path<String>, PathRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let id = event_id(path)?;
    let reserved = state.replies.reserve(&identity, BELIEF_REPLY).await?;
    let belief = state
        .storage(move |store| Ok(store.belief(&identity, id, now)?.as_ref().map(render)))
        .await?
        .ok_or_else(ApiError::not_found)??;
    Ok(([(CONTENT_TYPE, "application/json")], reserved.hold(belief)))
}

/// The person writes all that the target gets to know.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PromoteBody {
    belief_id: Uuid,
    decision: Decision,
    target: ScopePath,
    subject: String,
    predicate: String,
    #[serde(default)]
    qualifiers: UniqueMap,
    value: Value,
    #[serde(default = "one")]
    cardinality: Cardinality,
    valid: Object<Period>,
    reason: String,
    #[serde(default, deserialize_with = "not_null")]
    idempotency_key: Option<String>,
}

pub async fn promote(
    State(state): State<AppState>, Caller(identity): Caller, request: Request,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let body: PromoteBody = read(request).await?;
    let PromoteBody { subject, predicate, qualifiers, .. } = body;
    let promotion = Promotion {
        belief_id: body.belief_id,
        decision: body.decision,
        target: body.target,
        claim: Claim { subject, predicate, qualifiers: qualifiers.0 },
        value: body.value,
        cardinality: body.cardinality,
        valid: span(&body.valid)?,
        reason: body.reason,
        idempotency_key: body.idempotency_key,
    };
    let slot = write_slot(&state).await?;
    let promoted = state
        .storage(move |store| {
            // Held by the call itself, even if the client disconnects.
            let _slot = slot;
            store.promote(&identity, &promotion, now)
        })
        .await?;
    let body = json!({
        "event_id": promoted.event_id,
        "claim_id": promoted.claim_id,
        "revision": promoted.revision,
        "recorded_at": time(promoted.recorded_at)?,
        "replayed": promoted.replayed,
    });
    Ok((StatusCode::CREATED, Json(body)))
}

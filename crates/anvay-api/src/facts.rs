//! Recording, correcting and asking about facts.

use std::collections::BTreeMap;

use anvay_core::{
    Basis, Cardinality, Claim, Correction, Principal, ScopePath, Span, Timestamp, Version, not_null,
};
use anvay_storage::{Answer, ClaimState, FactChange, FactRequest, Question, Recorded};
use anvay_worker::now;
use axum::Json;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::response::IntoResponse;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::auth::Caller;
use crate::error::ApiError;
use crate::events::{is_json, read_body, write_slot};
use crate::jobs::time;
use crate::object::Object;
use crate::unique::UniqueMap;
use crate::{AppState, numbers};

const MAX_CLAIMS: usize = 100;
/// More than any answer takes: 1 MiB, and one claim with 250 versions of 15 KiB.
/// Quotes and line breaks are as large in the store, so only names can double.
const ANSWER_BYTES: usize = 8 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Period {
    from: String,
    /// Without it, until further notice.
    #[serde(default, deserialize_with = "not_null")]
    to: Option<String>,
}

pub const fn one() -> Cardinality {
    Cardinality::One
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordBody {
    scope: ScopePath,
    subject: String,
    predicate: String,
    #[serde(default)]
    qualifiers: UniqueMap,
    value: Value,
    valid: Object<Period>,
    #[serde(default)]
    verified: bool,
    #[serde(default = "one")]
    cardinality: Cardinality,
    #[serde(default)]
    sources: Vec<Uuid>,
    #[serde(default, deserialize_with = "not_null")]
    reason: Option<String>,
    #[serde(default, deserialize_with = "not_null")]
    idempotency_key: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CorrectBody {
    scope: ScopePath,
    subject: String,
    predicate: String,
    #[serde(default)]
    qualifiers: UniqueMap,
    /// Must be given: `null` withdraws, and leaving it out is a mistake.
    value: Value,
    valid: Object<Period>,
    #[serde(default, deserialize_with = "not_null")]
    replaces: Option<Value>,
    based_on: u64,
    #[serde(default)]
    sources: Vec<Uuid>,
    #[serde(default, deserialize_with = "not_null")]
    reason: Option<String>,
    #[serde(default, deserialize_with = "not_null")]
    idempotency_key: Option<String>,
}

const fn default_limit() -> usize {
    20
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AskBody {
    scope: ScopePath,
    subject: String,
    #[serde(default, deserialize_with = "not_null")]
    predicate: Option<String>,
    #[serde(default)]
    qualifiers: UniqueMap,
    #[serde(default, deserialize_with = "not_null")]
    valid_at: Option<String>,
    #[serde(default, deserialize_with = "not_null")]
    known_at: Option<String>,
    #[serde(default = "default_limit")]
    limit: usize,
}

pub async fn read<T: DeserializeOwned>(request: Request) -> Result<T, ApiError> {
    if !is_json(request.headers()) {
        return Err(ApiError::not_json());
    }
    let bytes = read_body(request).await?;
    // serde's message can quote the input, so only the position is returned.
    let Object(body) = serde_json::from_slice::<Object<T>>(&bytes).map_err(|error| {
        let (line, column) = (error.line(), error.column());
        ApiError::invalid(format!("body does not match the schema at line {line} column {column}"))
    })?;
    if numbers::all_exact(&bytes) {
        Ok(body)
    } else {
        Err(ApiError::invalid("a number cannot be stored exactly; send it as a string"))
    }
}

fn moment(name: &str, raw: &str) -> Result<Timestamp, ApiError> {
    let invalid =
        |_| ApiError::invalid(format!("{name} must be an RFC 3339 time with at most microseconds"));
    Timestamp::parse_rfc3339(raw).map_err(invalid)
}

pub fn span(Object(period): &Object<Period>) -> Result<Span, ApiError> {
    let to = period.to.as_deref().map(|to| moment("valid.to", to)).transpose()?;
    Ok(Span { from: moment("valid.from", &period.from)?, to })
}

async fn change(
    state: AppState, Caller(identity): Caller, request: FactRequest,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let slot = write_slot(&state).await?;
    let recorded = state
        .storage(move |store| {
            // Held by the call itself, even if the client disconnects.
            let _slot = slot;
            store.change_fact(&identity, &request, now)
        })
        .await?;
    let Recorded { claim_id, revision, recorded_at, replayed } = recorded;
    let body = json!({
        "claim_id": claim_id,
        "revision": revision,
        "recorded_at": time(recorded_at)?,
        "replayed": replayed,
    });
    Ok((StatusCode::CREATED, Json(body)))
}

pub async fn record(
    State(state): State<AppState>, caller: Caller, request: Request,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let body: RecordBody = read(request).await?;
    let valid = span(&body.valid)?;
    let RecordBody { subject, predicate, qualifiers, value, verified, cardinality, .. } = body;
    let request = FactRequest {
        scope: body.scope,
        claim: Claim { subject, predicate, qualifiers: qualifiers.0 },
        change: FactChange::Record { value, valid, verified, cardinality },
        sources: body.sources,
        reason: body.reason,
        idempotency_key: body.idempotency_key,
    };
    change(state, caller, request).await
}

pub async fn correct(
    State(state): State<AppState>, caller: Caller, request: Request,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let body: CorrectBody = read(request).await?;
    let valid = span(&body.valid)?;
    let CorrectBody { subject, predicate, qualifiers, value, replaces, based_on, .. } = body;
    let value = (!value.is_null()).then_some(value);
    let request = FactRequest {
        scope: body.scope,
        claim: Claim { subject, predicate, qualifiers: qualifiers.0 },
        change: FactChange::Correct { correction: Correction { value, valid, replaces }, based_on },
        sources: body.sources,
        reason: body.reason,
        idempotency_key: body.idempotency_key,
    };
    change(state, caller, request).await
}

#[derive(Serialize)]
struct SpanBody {
    from: String,
    to: Option<String>,
}

/// One value of a claim, as every reply shows it.
#[derive(Serialize)]
pub struct VersionBody<'a> {
    value: &'a Value,
    verified: bool,
    valid: SpanBody,
    recorded: SpanBody,
    #[serde(flatten)]
    basis: BasisBody<'a>,
    closed_by: Option<BasisBody<'a>>,
}

#[derive(Serialize)]
struct BasisBody<'a> {
    actor: &'a Principal,
    sources: &'a [Uuid],
    reason: Option<&'a str>,
}

fn basis(Basis { actor, sources, reason }: &Basis) -> BasisBody<'_> {
    BasisBody { actor, sources, reason: reason.as_deref() }
}

fn period(span: Span) -> Result<SpanBody, ApiError> {
    Ok(SpanBody { from: time(span.from)?, to: span.to.map(time).transpose()? })
}

pub fn version(version: &Version) -> Result<VersionBody<'_>, ApiError> {
    Ok(VersionBody {
        value: &version.value,
        verified: version.verified,
        valid: period(version.valid)?,
        recorded: period(version.recorded)?,
        basis: basis(&version.basis),
        closed_by: version.closed_by.as_ref().map(basis),
    })
}

#[derive(Serialize)]
struct ClaimBody<'a> {
    claim_id: Uuid,
    subject: &'a str,
    predicate: &'a str,
    qualifiers: &'a BTreeMap<String, String>,
    cardinality: Option<Cardinality>,
    revision: u64,
    versions: Vec<VersionBody<'a>>,
}

fn claim(state: &ClaimState) -> Result<ClaimBody<'_>, ApiError> {
    Ok(ClaimBody {
        claim_id: state.claim_id,
        subject: &state.claim.subject,
        predicate: &state.claim.predicate,
        qualifiers: &state.claim.qualifiers,
        cardinality: state.cardinality,
        revision: state.revision,
        versions: state.versions.iter().map(version).collect::<Result<_, _>>()?,
    })
}

#[derive(Serialize)]
struct AnswerBody<'a> {
    claims: Vec<ClaimBody<'a>>,
    more: bool,
    unreadable: bool,
}

fn render(answer: &Answer) -> Result<Vec<u8>, ApiError> {
    let claims = answer.claims.iter().map(claim).collect::<Result<_, _>>()?;
    let body = AnswerBody { claims, more: answer.more, unreadable: answer.unreadable };
    serde_json::to_vec(&body).map_err(|_| ApiError::unavailable())
}

pub async fn ask(
    State(state): State<AppState>, Caller(identity): Caller, request: Request,
) -> Result<impl IntoResponse, ApiError> {
    let body: AskBody = read(request).await?;
    if !(1..=MAX_CLAIMS).contains(&body.limit) {
        return Err(ApiError::invalid(format!("limit must be 1 to {MAX_CLAIMS}")));
    }
    let question = Question {
        subject: body.subject,
        predicate: body.predicate,
        qualifiers: body.qualifiers.0,
        valid_at: body.valid_at.map(|raw| moment("valid_at", &raw)).transpose()?,
        known_at: body.known_at.map(|raw| moment("known_at", &raw)).transpose()?,
        limit: body.limit,
    };
    let scope = body.scope;
    let reserved = state.replies.reserve(&identity, ANSWER_BYTES).await?;
    let answer = state
        .storage(move |store| Ok(render(&store.ask(&identity, &scope, &question, now)?)))
        .await??;
    Ok(([(CONTENT_TYPE, "application/json")], reserved.hold(answer)))
}

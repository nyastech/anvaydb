use std::sync::Arc;
use std::time::Duration;

use anvay_core::{Modality, Principal, ScopePath};
use anvay_recall::{Found, Pack};
use anvay_worker::now;
use axum::extract::{Request, State};
use axum::http::header::CONTENT_TYPE;
use axum::response::IntoResponse;
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;
use tokio::time::timeout;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Caller;
use crate::error::ApiError;
use crate::events::{is_json, read_body};
use crate::jobs::time;
use crate::object::Object;

/// Leaves room for 4,000 characters of any script.
const MAX_QUERY_BYTES: usize = 16 * 1024;
const MAX_LAYER_LIMIT: usize = 50;
const MAX_TEXT_BYTES: usize = 256 * 1024;
/// More than a reply takes, with 50 events of 16 labels each. Text can grow
/// sixfold as JSON.
const MAX_REPLY: usize = 6 * (MAX_TEXT_BYTES + 512 * 1024);
/// Recalls are short, and callers would rather have a refusal than a late answer.
const SLOT_TIMEOUT: Duration = Duration::from_secs(5);

const fn default_limit() -> usize {
    10
}

const fn default_text_bytes() -> usize {
    64 * 1024
}

#[derive(Deserialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Layer {
    Events,
    Episodes,
    Facts,
    Beliefs,
    Understanding,
}

const fn all_layers() -> [Layer; 5] {
    [Layer::Events, Layer::Episodes, Layer::Facts, Layer::Beliefs, Layer::Understanding]
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LayerLimits {
    #[serde(default = "default_limit")]
    events: usize,
    #[serde(default = "default_limit")]
    episodes: usize,
    #[serde(default = "default_limit")]
    facts: usize,
    #[serde(default = "default_limit")]
    beliefs: usize,
    #[serde(default = "default_limit")]
    understanding: usize,
}

impl Default for LayerLimits {
    fn default() -> Self {
        let limit = default_limit();
        Self { events: limit, episodes: limit, facts: limit, beliefs: limit, understanding: limit }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Budgets {
    #[serde(default = "no_limits")]
    per_layer_limits: Object<LayerLimits>,
    #[serde(default = "default_text_bytes")]
    max_text_bytes: usize,
}

fn no_limits() -> Object<LayerLimits> {
    Object(LayerLimits::default())
}

fn no_budgets() -> Object<Budgets> {
    Object(Budgets { per_layer_limits: no_limits(), max_text_bytes: default_text_bytes() })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecallBody {
    scope: ScopePath,
    query: String,
    #[serde(default = "every_layer")]
    include: Vec<Layer>,
    #[serde(default = "no_budgets")]
    budgets: Object<Budgets>,
}

fn every_layer() -> Vec<Layer> {
    all_layers().to_vec()
}

fn parse(bytes: &[u8]) -> Result<RecallBody, ApiError> {
    // serde's message can quote the input, so only the position is returned.
    let Object(body): Object<RecallBody> = serde_json::from_slice(bytes).map_err(|error| {
        let (line, column) = (error.line(), error.column());
        ApiError::invalid(format!("body does not match the schema at line {line} column {column}"))
    })?;
    if body.query.trim().is_empty() || body.query.len() > MAX_QUERY_BYTES {
        return Err(ApiError::invalid(format!("query must have 1 to {MAX_QUERY_BYTES} bytes")));
    }
    let limits = &body.budgets.0.per_layer_limits.0;
    let largest = [limits.events, limits.episodes, limits.facts, limits.beliefs];
    if largest.into_iter().chain([limits.understanding]).any(|limit| limit > MAX_LAYER_LIMIT) {
        return Err(ApiError::invalid(format!("a layer limit may be at most {MAX_LAYER_LIMIT}")));
    }
    if body.budgets.0.max_text_bytes > MAX_TEXT_BYTES {
        return Err(ApiError::invalid(format!("max_text_bytes may be at most {MAX_TEXT_BYTES}")));
    }
    Ok(body)
}

#[derive(Serialize)]
struct Context<'a> {
    observed_at: String,
    labels: &'a [String],
}

#[derive(Serialize)]
struct Item<'a> {
    id: Uuid,
    text: &'a str,
    truncated: bool,
    scope: &'a ScopePath,
    actor: &'a Principal,
    modality: Modality,
    context: Context<'a>,
    recorded_at: String,
}

/// A layer that was not asked for is left out.
#[derive(Serialize)]
struct Layers<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    events: Option<Vec<Item<'a>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    episodes: Option<[(); 0]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    facts: Option<[(); 0]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    beliefs: Option<[(); 0]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    understanding: Option<[(); 0]>,
}

#[derive(Serialize)]
struct Index {
    up_to_date: bool,
}

#[derive(Serialize)]
struct Reply<'a> {
    layers: Layers<'a>,
    index: Index,
}

fn item(found: &Found) -> Result<Item<'_>, ApiError> {
    Ok(Item {
        id: found.event_id,
        text: &found.text,
        truncated: found.truncated,
        scope: &found.scope,
        actor: &found.actor,
        modality: found.modality,
        context: Context { observed_at: time(found.observed_at)?, labels: &found.labels },
        recorded_at: time(found.recorded_at)?,
    })
}

fn render(pack: &Pack, include: &[Layer]) -> Result<Vec<u8>, ApiError> {
    let events: Vec<_> = pack.events.iter().map(item).collect::<Result<_, _>>()?;
    let empty = |layer| include.contains(&layer).then_some([]);
    let layers = Layers {
        events: include.contains(&Layer::Events).then_some(events),
        episodes: empty(Layer::Episodes),
        facts: empty(Layer::Facts),
        beliefs: empty(Layer::Beliefs),
        understanding: empty(Layer::Understanding),
    };
    let reply = Reply { layers, index: Index { up_to_date: pack.up_to_date } };
    serde_json::to_vec(&reply).map_err(|_| ApiError::unavailable())
}

pub async fn recall(
    State(state): State<AppState>, Caller(identity): Caller, request: Request,
) -> Result<impl IntoResponse, ApiError> {
    if !is_json(request.headers()) {
        return Err(ApiError::not_json());
    }
    let body = parse(&read_body(request).await?)?;
    let reserved = state.replies.reserve(&identity, MAX_REPLY).await?;
    let slot = timeout(SLOT_TIMEOUT, Arc::clone(&state.recalls).acquire_owned())
        .await
        .map_err(|_| ApiError::busy())?
        .map_err(|_| ApiError::unavailable())?;
    let recall = state.recall.clone();
    let reply = spawn_blocking(move || {
        // Held while it runs, even if the client has given up.
        let _slot = slot;
        let budgets = body.budgets.0;
        let wanted = body.include.contains(&Layer::Events);
        let limit = if wanted { budgets.per_layer_limits.0.events } else { 0 };
        let found = recall.search(&identity, &body.scope, &body.query, limit, now)?;
        let pack = recall.deliver(&identity, found, budgets.max_text_bytes, now)?;
        render(&pack, &body.include)
    })
    .await
    .map_err(|_| ApiError::unavailable())??;
    Ok(([(CONTENT_TYPE, "application/json")], reserved.hold(reply)))
}

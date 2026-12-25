use std::collections::HashSet;

use anvay_core::ScopePath;
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::error::ApiError;
use crate::object::Object;

/// Leaves room for 4,000 characters of any script.
const MAX_QUERY_BYTES: usize = 16 * 1024;
const MAX_LAYER_LIMIT: usize = 50;
const MAX_TEXT_BYTES: usize = 256 * 1024;
/// An agent and six peers.
const MAX_SCOPES: usize = 7;
/// Over all scopes of a batch, and the same for facts.
const MAX_BATCH_EVENTS: usize = 100;

const fn default_limit() -> usize {
    10
}

const fn default_text_bytes() -> usize {
    64 * 1024
}

#[derive(Deserialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum Layer {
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
pub struct LayerLimits {
    #[serde(default = "default_limit")]
    pub events: usize,
    #[serde(default = "default_limit")]
    episodes: usize,
    #[serde(default = "default_limit")]
    pub facts: usize,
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
pub struct Budgets {
    #[serde(default = "no_limits")]
    pub per_layer_limits: Object<LayerLimits>,
    #[serde(default = "default_text_bytes")]
    pub max_text_bytes: usize,
}

fn no_limits() -> Object<LayerLimits> {
    Object(LayerLimits::default())
}

fn no_budgets() -> Object<Budgets> {
    Object(Budgets { per_layer_limits: no_limits(), max_text_bytes: default_text_bytes() })
}

/// The parts that a recall of one scope and of several have in common.
pub struct Ask {
    pub query: String,
    pub include: Vec<Layer>,
    pub budgets: Budgets,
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BatchBody {
    scopes: Vec<ScopePath>,
    query: String,
    #[serde(default = "every_layer")]
    include: Vec<Layer>,
    #[serde(default = "no_budgets")]
    budgets: Object<Budgets>,
}

fn every_layer() -> Vec<Layer> {
    all_layers().to_vec()
}

fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, ApiError> {
    // serde's message can quote the input, so only the position is returned.
    let Object(body): Object<T> = serde_json::from_slice(bytes).map_err(|error| {
        let (line, column) = (error.line(), error.column());
        ApiError::invalid(format!("body does not match the schema at line {line} column {column}"))
    })?;
    Ok(body)
}

impl Ask {
    fn check(self) -> Result<Self, ApiError> {
        if self.query.trim().is_empty() || self.query.len() > MAX_QUERY_BYTES {
            return Err(ApiError::invalid(format!("query must have 1 to {MAX_QUERY_BYTES} bytes")));
        }
        let limits = &self.budgets.per_layer_limits.0;
        let all =
            [limits.events, limits.episodes, limits.facts, limits.beliefs, limits.understanding];
        if all.into_iter().any(|limit| limit > MAX_LAYER_LIMIT) {
            return Err(ApiError::invalid(format!(
                "a layer limit may be at most {MAX_LAYER_LIMIT}"
            )));
        }
        if self.budgets.max_text_bytes > MAX_TEXT_BYTES {
            return Err(ApiError::invalid(format!(
                "max_text_bytes may be at most {MAX_TEXT_BYTES}"
            )));
        }
        Ok(self)
    }

    /// How many facts each scope may return.
    pub fn facts(&self) -> usize {
        let wanted = self.include.contains(&Layer::Facts);
        if wanted { self.budgets.per_layer_limits.0.facts } else { 0 }
    }

    /// How many events each scope may return.
    pub fn events(&self) -> usize {
        let wanted = self.include.contains(&Layer::Events);
        if wanted { self.budgets.per_layer_limits.0.events } else { 0 }
    }
}

pub fn parse(bytes: &[u8]) -> Result<(ScopePath, Ask), ApiError> {
    let RecallBody { scope, query, include, budgets } = decode(bytes)?;
    Ok((scope, Ask { query, include, budgets: budgets.0 }.check()?))
}

pub fn parse_batch(bytes: &[u8]) -> Result<(Vec<ScopePath>, Ask), ApiError> {
    let BatchBody { scopes, query, include, budgets } = decode(bytes)?;
    let ask = Ask { query, include, budgets: budgets.0 }.check()?;
    if !(1..=MAX_SCOPES).contains(&scopes.len()) {
        return Err(ApiError::invalid(format!("a batch must have 1 to {MAX_SCOPES} scopes")));
    }
    let different: HashSet<&str> = scopes.iter().map(ScopePath::as_str).collect();
    if different.len() < scopes.len() {
        return Err(ApiError::invalid("a batch may name each scope once"));
    }
    if scopes.len() * ask.events().max(ask.facts()) > MAX_BATCH_EVENTS {
        return Err(ApiError::invalid(format!(
            "scopes times the events or facts limit may be at most {MAX_BATCH_EVENTS}"
        )));
    }
    Ok((scopes, ask))
}

use std::collections::{BTreeMap, HashSet};

use anvay_core::{ScopePath, Topic};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::error::ApiError;
use crate::object::Object;
use crate::unique::UniqueMap;

/// Leaves room for 4,000 characters of any script.
const MAX_QUERY_BYTES: usize = 16 * 1024;
const MAX_LAYER_LIMIT: usize = 50;
const MAX_TEXT_BYTES: usize = 256 * 1024;
/// An agent and six peers.
const MAX_SCOPES: usize = 7;
/// Over all scopes of a batch, for each layer.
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
    pub episodes: usize,
    #[serde(default = "default_limit")]
    pub facts: usize,
    #[serde(default = "default_limit")]
    pub beliefs: usize,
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
    /// With names as a topic writes them.
    pub campaign: BTreeMap<String, String>,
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
    #[serde(default)]
    campaign: UniqueMap,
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
    #[serde(default)]
    campaign: UniqueMap,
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
    fn new(
        query: String, include: Vec<Layer>, budgets: Object<Budgets>, campaign: &UniqueMap,
    ) -> Result<Self, ApiError> {
        // Written like the campaigns of beliefs, so that they can be compared.
        let campaign = Topic::new("any", &campaign.0)
            .map_err(|_| {
                ApiError::invalid("campaign must have at most 8 different names of 1 to 256 bytes")
            })?
            .campaign;
        Self { query, include, budgets: budgets.0, campaign }.check()
    }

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

    /// How many beliefs each scope may return.
    pub fn beliefs(&self) -> usize {
        let wanted = self.include.contains(&Layer::Beliefs);
        if wanted { self.budgets.per_layer_limits.0.beliefs } else { 0 }
    }

    /// How many episodes each scope may return. They are found through events, so there are
    /// none for a caller who allows no events, and whose query must not be sent anywhere.
    pub fn episodes(&self) -> usize {
        let events = self.budgets.per_layer_limits.0.events;
        let wanted = self.include.contains(&Layer::Episodes) && events > 0;
        if wanted { self.budgets.per_layer_limits.0.episodes } else { 0 }
    }

    /// How many events each scope may return.
    pub fn events(&self) -> usize {
        let wanted = self.include.contains(&Layer::Events);
        if wanted { self.budgets.per_layer_limits.0.events } else { 0 }
    }
}

pub fn parse(bytes: &[u8]) -> Result<(ScopePath, Ask), ApiError> {
    let RecallBody { scope, query, include, budgets, campaign } = decode(bytes)?;
    Ok((scope, Ask::new(query, include, budgets, &campaign)?))
}

pub fn parse_batch(bytes: &[u8]) -> Result<(Vec<ScopePath>, Ask), ApiError> {
    let BatchBody { scopes, query, include, budgets, campaign } = decode(bytes)?;
    let ask = Ask::new(query, include, budgets, &campaign)?;
    if !(1..=MAX_SCOPES).contains(&scopes.len()) {
        return Err(ApiError::invalid(format!("a batch must have 1 to {MAX_SCOPES} scopes")));
    }
    let different: HashSet<&str> = scopes.iter().map(ScopePath::as_str).collect();
    if different.len() < scopes.len() {
        return Err(ApiError::invalid("a batch may name each scope once"));
    }
    let largest = [ask.events(), ask.facts(), ask.beliefs(), ask.episodes()].into_iter().max();
    if scopes.len() * largest.unwrap_or(0) > MAX_BATCH_EVENTS {
        return Err(ApiError::invalid(format!(
            "scopes times the limit of any layer may be at most {MAX_BATCH_EVENTS}"
        )));
    }
    Ok((scopes, ask))
}

use std::collections::BTreeMap;

use anvay_core::{Modality, Principal, ScopePath};
use anvay_recall::{Found, FoundFact, Pack, Semantic};
use serde::Serialize;
use uuid::Uuid;

use super::body::Layer;
use crate::error::ApiError;
use crate::facts::{VersionBody, version};
use crate::jobs::time;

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

/// A fact, with the same names for its text and time as an event.
#[derive(Serialize)]
struct FactItem<'a> {
    id: Uuid,
    text: &'a str,
    subject: &'a str,
    predicate: &'a str,
    qualifiers: &'a BTreeMap<String, String>,
    revision: u64,
    context: FactContext,
    #[serde(flatten)]
    version: VersionBody<'a>,
}

#[derive(Serialize)]
struct FactContext {
    observed_at: String,
}

fn fact(found: &FoundFact) -> Result<FactItem<'_>, ApiError> {
    Ok(FactItem {
        id: found.claim_id,
        text: &found.text,
        subject: &found.claim.subject,
        predicate: &found.claim.predicate,
        qualifiers: &found.claim.qualifiers,
        revision: found.revision,
        context: FactContext { observed_at: time(found.version.recorded.from)? },
        version: version(&found.version)?,
    })
}

/// A layer that was not asked for is left out.
#[derive(Serialize)]
struct Layers<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    events: Option<Vec<Item<'a>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    episodes: Option<[(); 0]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    facts: Option<Vec<FactItem<'a>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    beliefs: Option<[(); 0]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    understanding: Option<[(); 0]>,
}

#[derive(Serialize)]
struct Index {
    up_to_date: bool,
}

/// What one scope returned.
#[derive(Serialize)]
struct Answer<'a> {
    layers: Layers<'a>,
    more_facts: bool,
    index: Index,
    semantic: &'static str,
}

/// One scope of a batch. Without an answer, the caller may not recall it, or
/// it does not exist.
#[derive(Serialize)]
struct Entry<'a> {
    scope: &'a ScopePath,
    status: &'static str,
    #[serde(flatten)]
    answer: Option<Answer<'a>>,
}

#[derive(Serialize)]
struct Batch<'a> {
    results: Vec<Entry<'a>>,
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

fn answer<'a>(pack: &'a Pack, include: &[Layer]) -> Result<Answer<'a>, ApiError> {
    let events: Vec<_> = pack.events.iter().map(item).collect::<Result<_, _>>()?;
    let facts: Vec<_> = pack.facts.iter().map(fact).collect::<Result<_, _>>()?;
    let empty = |layer| include.contains(&layer).then_some([]);
    let layers = Layers {
        events: include.contains(&Layer::Events).then_some(events),
        episodes: empty(Layer::Episodes),
        facts: include.contains(&Layer::Facts).then_some(facts),
        beliefs: empty(Layer::Beliefs),
        understanding: empty(Layer::Understanding),
    };
    let semantic = match pack.semantic {
        Semantic::Off => "off",
        Semantic::Complete => "ok",
        Semantic::Partial => "partial",
        Semantic::Unavailable => "unavailable",
    };
    let index = Index { up_to_date: pack.up_to_date };
    Ok(Answer { layers, more_facts: pack.more_facts, index, semantic })
}

pub fn render(pack: &Pack, include: &[Layer]) -> Result<Vec<u8>, ApiError> {
    serde_json::to_vec(&answer(pack, include)?).map_err(|_| ApiError::unavailable())
}

pub fn render_batch(
    packs: &[(ScopePath, Option<Pack>)], include: &[Layer],
) -> Result<Vec<u8>, ApiError> {
    let mut results = Vec::with_capacity(packs.len());
    for (scope, pack) in packs {
        let answer = pack.as_ref().map(|pack| answer(pack, include)).transpose()?;
        let status = if answer.is_some() { "ok" } else { "denied" };
        results.push(Entry { scope, status, answer });
    }
    serde_json::to_vec(&Batch { results }).map_err(|_| ApiError::unavailable())
}

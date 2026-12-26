use std::collections::BTreeMap;

use anvay_core::{Decision, Modality, Principal, ScopePath};
use anvay_recall::{Found, FoundBelief, FoundEpisode, FoundFact, Pack, Semantic};
use serde::Serialize;
use uuid::Uuid;

use super::body::Layer;
use crate::error::ApiError;
use crate::facts::{VersionBody, version};
use crate::jobs::time;

/// Events that a belief names for each side.
const MAX_SOURCES: usize = 16;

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

/// A belief without its reviews. A lookup returns those.
#[derive(Serialize)]
struct BeliefItem<'a> {
    id: Uuid,
    text: &'a str,
    subject: &'a str,
    campaign: &'a BTreeMap<String, String>,
    decision: Option<Decision>,
    approvals: u32,
    rejections: u32,
    score: f64,
    /// The newest events behind the votes on each side.
    approved_by: Vec<Uuid>,
    rejected_by: Vec<Uuid>,
}

fn belief(found: &FoundBelief) -> BeliefItem<'_> {
    let newest = |decision| found.belief.sources(decision).take(MAX_SOURCES).collect();
    BeliefItem {
        id: found.belief.belief_id,
        text: &found.text,
        subject: &found.belief.topic.subject,
        campaign: &found.belief.topic.campaign,
        decision: found.decision,
        approvals: found.approvals,
        rejections: found.rejections,
        score: found.score(),
        approved_by: newest(Decision::Approve),
        rejected_by: newest(Decision::Reject),
    }
}

#[derive(Serialize)]
struct EpisodeItem<'a> {
    id: &'a str,
    text: &'a str,
    events: &'a [Uuid],
    event_count: usize,
    more_events: bool,
    context: FactContext,
    ended_at: String,
}

fn episode(found: &FoundEpisode) -> Result<EpisodeItem<'_>, ApiError> {
    Ok(EpisodeItem {
        id: &found.label,
        text: &found.text,
        events: &found.events,
        event_count: found.count,
        more_events: found.more,
        context: FactContext { observed_at: time(found.started_at)? },
        ended_at: time(found.ended_at)?,
    })
}

/// A layer that was not asked for is left out.
#[derive(Serialize)]
struct Layers<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    events: Option<Vec<Item<'a>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    episodes: Option<Vec<EpisodeItem<'a>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    facts: Option<Vec<FactItem<'a>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    beliefs: Option<Vec<BeliefItem<'a>>>,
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
    more_beliefs: bool,
    other_campaigns: bool,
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
    let beliefs = pack.beliefs.iter().map(belief).collect();
    let episodes = pack.episodes.iter().map(episode).collect::<Result<_, _>>()?;
    let layers = Layers {
        events: include.contains(&Layer::Events).then_some(events),
        episodes: include.contains(&Layer::Episodes).then_some(episodes),
        facts: include.contains(&Layer::Facts).then_some(facts),
        beliefs: include.contains(&Layer::Beliefs).then_some(beliefs),
        understanding: include.contains(&Layer::Understanding).then_some([]),
    };
    let semantic = match pack.semantic {
        Semantic::Off => "off",
        Semantic::Complete => "ok",
        Semantic::Partial => "partial",
        Semantic::Unavailable => "unavailable",
    };
    let index = Index { up_to_date: pack.up_to_date };
    Ok(Answer {
        layers,
        more_facts: pack.more_facts,
        more_beliefs: pack.more_beliefs,
        other_campaigns: pack.other_campaigns,
        index,
        semantic,
    })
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

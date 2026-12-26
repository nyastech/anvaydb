//! V08a: recall and capture while reviews arrive, and what beliefs and policies rest on.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anvay_core::{Action, Content, Grant, Modality, Principal, ScopePath, Timestamp};
use anvay_storage::Store;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::time::Instant;
use uuid::Uuid;

use crate::data::{self, Random, TENANTS, WORKSPACES};
use crate::learned::{self, Decided};
use crate::server::{CLIENTS, Server, paced};
use crate::{Args, Result, Times, copy_to_disk, median};

const SEED: u64 = 20_261_228;
/// Of these, one in five captures a review.
const REQUESTS_PER_SECOND: u32 = 25;
const TOPICS: usize = 20;
/// Each topic holds in one of these campaigns.
const AREAS: usize = 4;
const REVIEWERS: usize = 9;
/// Events of one run, which form an episode.
const PER_RUN: usize = 10;
/// May promote what the agents of its tenant have learned.
const PERSON: &str = "user:bench";
const TARGET: &str = "org:policies";
/// Policies that are tried in each run. Half of those made then lose their reviews.
const POLICIES: usize = 40;

struct Workload {
    runs: usize,
    events: usize,
    reviews: usize,
    requests: usize,
}

const FULL: Workload = Workload { runs: 5, events: 100_000, reviews: 20_000, requests: 1_500 };
const SHORT: Workload = Workload { runs: 1, events: 4_000, reviews: 2_000, requests: 250 };

#[derive(Serialize)]
pub struct Measurement {
    run: usize,
    events: usize,
    reviews: usize,
    copies: usize,
    scopes: usize,
    beliefs_per_scope: usize,
    clients: usize,
    recalls: usize,
    recall: Times,
    captures: usize,
    capture: Times,
    /// Beliefs that did not have a review right after its acknowledgement.
    stale: usize,
    errors: usize,
    /// Beliefs that were compared with what was captured, and those that differed.
    claims: usize,
    unsupported_claims: usize,
    /// Promotions that were tried, and wrong outcomes or policies left without a review.
    policies: usize,
    unsupported_policies: usize,
    seconds: f64,
    peak_rss_kib: u64,
}

/// One review, as the benchmark remembers it.
#[derive(Clone)]
struct Said {
    reviewer: usize,
    /// No two decisions of a reviewer have the same time.
    second: usize,
    reject: bool,
}

#[derive(Default, Clone)]
struct Topic {
    said: Vec<Said>,
    events: Vec<Uuid>,
}

impl Topic {
    /// How many approve and reject by their latest decision.
    fn tally(&self) -> (u64, u64) {
        let mut latest: BTreeMap<usize, &Said> = BTreeMap::new();
        for said in &self.said {
            let last = latest.entry(said.reviewer).or_insert(said);
            if last.second <= said.second {
                *last = said;
            }
        }
        let rejecting = latest.values().filter(|said| said.reject).count() as u64;
        (latest.len() as u64 - rejecting, rejecting)
    }
}

/// By workspace and topic.
type Known = BTreeMap<(usize, usize), Topic>;

fn subject(topic: usize) -> String {
    format!("vendors {}", data::word(data::VOCABULARY + topic))
}

fn area(topic: usize) -> Value {
    json!({ "area": format!("area{}", topic % AREAS) })
}

fn say(random: &mut Random, second: usize) -> Said {
    let reviewer = random.below(REVIEWERS);
    Said { reviewer, second, reject: random.below(5) < 3 }
}

fn review(random: &mut Random, topic: usize, said: &Said) -> Value {
    let words = 5 + random.below(20);
    let at = Timestamp::from_micros(
        1_780_000_000_000_000 + i64::try_from(said.second).unwrap_or_default() * 1_000_000,
    );
    json!({ "review": {
        "subject": subject(topic),
        "campaign": area(topic),
        "decision": if said.reject { "reject" } else { "approve" },
        "reviewer": format!("user:reviewer{}", said.reviewer),
        "decided_at": at.to_rfc3339().unwrap_or_default(),
        "reason": data::words(random, words),
    } })
}

fn grant_all(store: &Store, tenant: usize, id: Uuid) -> Result<()> {
    store.add_credential(id, &Principal::parse(PERSON)?, &person(tenant), None)?;
    let grant = |principal: &str, scope: &str, action| -> Result<()> {
        let (principal, scope) = (Principal::parse(principal)?, ScopePath::parse(scope)?);
        let grant = Grant { principal, scope, action, expires_at: None, revoked: false };
        Ok(store.put_grant(id, &grant)?)
    };
    for workspace in (tenant..WORKSPACES).step_by(TENANTS) {
        grant("agent:bench", &data::scope(workspace), Action::Erase)?;
        grant(PERSON, &data::scope(workspace), Action::Recall)?;
    }
    grant(PERSON, TARGET, Action::Recall)?;
    grant(PERSON, TARGET, Action::Promote)
}

fn person(tenant: usize) -> String {
    format!("bench-person-{tenant}")
}

/// Returns what was said, and how many reviews are copies.
fn fill(dir: &Path, workload: &Workload) -> Result<(Known, usize)> {
    let (store, callers) = data::store(dir)?;
    for (tenant, caller) in callers.iter().enumerate() {
        grant_all(&store, tenant, caller.tenant())?;
    }
    let mut random = Random::new(SEED);
    let (mut known, mut copies) = (Known::new(), 0);
    let every = workload.events / workload.reviews;
    for number in 0..workload.events {
        let is_review = number % every == 0;
        let workspace =
            if is_review { random.below(WORKSPACES) } else { random.skewed(WORKSPACES) };
        let mut said = None;
        let content = if is_review {
            let topic = random.below(TOPICS);
            let of = known.entry((workspace, topic)).or_default();
            // The first of a topic cannot be a copy, so half of all are.
            let old = (random.below(9) < 5 && !of.said.is_empty())
                .then(|| of.said.get(random.below(of.said.len())).cloned());
            copies += usize::from(old.is_some());
            let new = old.flatten().unwrap_or_else(|| say(&mut random, number));
            let data = review(&mut random, topic, &new);
            said = Some((topic, new));
            Content::Json { data }
        } else {
            data::content(&mut random, workspace)
        };
        let mut request = data::request(content, workspace, i64::try_from(number)?)?;
        if !is_review {
            request.modality = Modality::Observation;
        }
        request.labels.push(format!("run:{}", number / (PER_RUN * WORKSPACES)));
        let event_id = store
            .capture(data::caller(&callers, workspace)?, &request, || Timestamp::from_micros(0))?
            .event_id;
        if let Some((topic, said)) = said {
            let of = known.entry((workspace, topic)).or_default();
            of.said.push(said);
            of.events.push(event_id);
        }
    }
    Ok((known, copies))
}

enum Done {
    Capture { time: Duration, correct: bool, stale: bool },
    Recall { time: Duration, correct: bool },
}

/// `None` for any answer but a complete one.
async fn recall(server: &Server, workspace: usize, body: &Value) -> Option<Value> {
    let response = server.post(workspace, "/v1/recall", body).await.ok()?;
    if response.status() != 200 {
        return None;
    }
    response.json().await.ok()
}

fn list<'a>(answer: &'a Value, path: &str) -> &'a [Value] {
    answer.pointer(path).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

async fn capture(
    server: &Server, known: &Mutex<Known>, random: &mut Random, index: usize, due: Instant,
) -> Result<Done> {
    let (workspace, topic) = (random.below(WORKSPACES), random.below(TOPICS));
    // Later than all that the store was filled with.
    let said = say(random, 10_000_000 + index);
    let data = review(random, topic, &said);
    let content = json!({ "kind": "json", "data": data });
    let sent = server.send_feedback(workspace, &content).await;
    let time = due.elapsed();
    let Ok(reply) = sent else {
        return Ok(Done::Capture { time, correct: false, stale: false });
    };
    let id = reply.get("event_id").and_then(Value::as_str).ok_or("no event_id")?.to_owned();
    let belief = reply.pointer("/review/belief_id").and_then(Value::as_str);
    let belief = belief.ok_or("the review does not count")?;
    let found = server.get(workspace, &format!("/v1/beliefs/{belief}")).await?;
    let correct = found.status() == 200;
    let found: Value = found.json().await?;
    let has_it = |vote: &Value| vote.get("event_id").and_then(Value::as_str) == Some(id.as_str());
    let stale = !list(&found, "/reviews").iter().any(has_it);
    let mut known = known.lock().unwrap_or_else(PoisonError::into_inner);
    let of = known.entry((workspace, topic)).or_default();
    of.said.push(said);
    of.events.push(Uuid::parse_str(&id)?);
    drop(known);
    Ok(Done::Capture { time, correct, stale })
}

async fn request(
    server: &Server, known: &Mutex<Known>, seed: u64, index: usize, due: Instant,
) -> Result<Done> {
    let mut random = Random::new(seed ^ (index as u64) << 20);
    if index % 5 == 4 {
        return capture(server, known, &mut random, index, due).await;
    }
    let (workspace, topic) = (random.skewed(WORKSPACES), random.below(TOPICS));
    let words = 1 + random.below(6);
    let query = format!("{} {}", subject(topic), data::words(&mut random, words));
    // A short run does not have a review for every topic.
    let expects_belief = {
        let known = known.lock().unwrap_or_else(PoisonError::into_inner);
        known.contains_key(&(workspace, topic))
    };
    // All layers, as by default.
    let body = json!({ "scope": data::scope(workspace), "query": query, "campaign": area(topic) });
    let answer = recall(server, workspace, &body).await;
    let complete = |answer: &Value| {
        let some = |layer: &str| !list(answer, &format!("/layers/{layer}")).is_empty();
        some("events") && some("episodes") && (some("beliefs") || !expects_belief)
    };
    Ok(Done::Recall { time: due.elapsed(), correct: answer.as_ref().is_some_and(complete) })
}

/// Whether the event is a review of this subject with this decision.
async fn supports(
    server: &Server, workspace: usize, id: &str, topic: usize, decision: &str,
) -> Result<bool> {
    let event = server.get(workspace, &format!("/v1/events/{id}")).await?;
    if event.status() != 200 {
        return Ok(false);
    }
    let event: Value = event.json().await?;
    let is = |name: &str, value: &str| {
        event.pointer(&format!("/content/data/review/{name}")).and_then(Value::as_str)
            == Some(value)
    };
    Ok(is("subject", &subject(topic)) && is("decision", decision))
}

/// Compares all beliefs of one workspace with what was captured. Returns how many differ.
async fn count_unsupported(server: &Server, workspace: usize, known: &Known) -> Result<usize> {
    let mut wrong = 0;
    for part in 0..AREAS {
        let body = json!({
            "scope": data::scope(workspace), "query": "vendors", "campaign": area(part),
            "include": ["beliefs"], "budgets": { "per_layer_limits": { "beliefs": 50 } },
        });
        let answer = recall(server, workspace, &body).await.ok_or("a recall failed")?;
        let beliefs = list(&answer, "/layers/beliefs");
        let topics: Vec<usize> = (part..TOPICS)
            .step_by(AREAS)
            .filter(|topic| known.contains_key(&(workspace, *topic)))
            .collect();
        wrong += beliefs.len().abs_diff(topics.len());
        for topic in topics {
            let is_it = |belief: &&Value| {
                belief.get("subject").and_then(Value::as_str) == Some(subject(topic).as_str())
            };
            let Some(belief) = beliefs.iter().find(is_it) else {
                wrong += 1;
                continue;
            };
            let count = |name: &str| belief.get(name).and_then(Value::as_u64);
            let tally = known.get(&(workspace, topic)).map_or((0, 0), Topic::tally);
            let mut right =
                (count("approvals"), count("rejections")) == (Some(tally.0), Some(tally.1));
            for (side, decision) in [("approved_by", "approve"), ("rejected_by", "reject")] {
                let sources = belief.get(side).and_then(Value::as_array).ok_or("no sources")?;
                let votes = if side == "approved_by" { tally.0 } else { tally.1 };
                right &= sources.is_empty() == (votes == 0);
                for id in sources.iter().filter_map(Value::as_str) {
                    right &= supports(server, workspace, id, topic, decision).await?;
                }
            }
            wrong += usize::from(!right);
        }
    }
    Ok(wrong)
}

fn promotion(belief_id: &str, number: usize) -> Value {
    json!({
        "belief_id": belief_id, "decision": "reject", "target": TARGET,
        "subject": format!("policy {number}"), "predicate": "allowed", "value": false,
        "valid": { "from": "2026-01-01T00:00:00Z" }, "reason": "They only resell.",
    })
}

/// The belief's ID, through the reply to a recall.
async fn belief_id(server: &Server, workspace: usize, topic: usize) -> Result<String> {
    let body = json!({
        "scope": data::scope(workspace), "query": subject(topic), "campaign": area(topic),
        "include": ["beliefs"], "budgets": { "per_layer_limits": { "beliefs": 50 } },
    });
    let answer = recall(server, workspace, &body).await.ok_or("a recall failed")?;
    let wanted = subject(topic);
    let mut beliefs = list(&answer, "/layers/beliefs").iter();
    let found = beliefs
        .find(|belief| belief.get("subject").and_then(Value::as_str) == Some(wanted.as_str()));
    let id = found.and_then(|belief| belief.get("id")?.as_str());
    Ok(id.ok_or("a belief is missing")?.to_owned())
}

/// Tries to promote beliefs, erases all reviews of every other one, and looks for the
/// policies. Returns how many were not as they must be.
async fn count_wrong_policies(server: &Server, known: &Known) -> Result<usize> {
    let mut wrong = 0;
    let step = known.len() / POLICIES;
    for (number, ((workspace, topic), said)) in
        known.iter().step_by(step.max(1)).take(POLICIES).enumerate()
    {
        let (workspace, topic) = (*workspace, *topic);
        let token = person(data::tenant(workspace));
        let id = belief_id(server, workspace, topic).await?;
        let made = server.post_as(&token, "/v1/beliefs/promote", &promotion(&id, number)).await?;
        let (approve, reject) = said.tally();
        let allowed = reject > approve;
        wrong += usize::from(made.status() != if allowed { 201 } else { 409 });
        let erased = number % 2 == 0;
        if erased {
            let body = json!({ "scope": data::scope(workspace), "event_ids": said.events });
            let done = server.post(workspace, "/v1/events/erase", &body).await?;
            wrong += usize::from(done.status() != 202);
        }
        let question = json!({ "scope": TARGET, "subject": format!("policy {number}") });
        let answer = server.post_as(&token, "/v1/facts/ask", &question).await?;
        let answer: Value = answer.json().await?;
        let claims = answer.get("claims").and_then(Value::as_array).ok_or("no claims")?;
        wrong += usize::from(claims.is_empty() == (allowed && !erased));
    }
    Ok(wrong)
}

fn summarize(run: usize, workload: &Workload, copies: usize, done: Vec<Done>) -> Measurement {
    let (mut recalls, mut captures) = (Vec::new(), Vec::new());
    let (mut errors, mut late) = (0, 0);
    for request in done {
        let correct = match request {
            Done::Capture { time, correct, stale } => {
                captures.push(time);
                late += usize::from(stale);
                correct
            }
            Done::Recall { time, correct } => {
                recalls.push(time);
                correct
            }
        };
        errors += usize::from(!correct);
    }
    Measurement {
        run,
        events: workload.events,
        reviews: workload.reviews,
        copies,
        scopes: WORKSPACES,
        beliefs_per_scope: TOPICS,
        clients: CLIENTS,
        recalls: recalls.len(),
        recall: Times::of(recalls),
        captures: captures.len(),
        capture: Times::of(captures),
        stale: late,
        errors,
        claims: 0,
        unsupported_claims: 0,
        policies: 0,
        unsupported_policies: 0,
        seconds: 0.0,
        peak_rss_kib: 0,
    }
}

/// Waits until the index has all beliefs.
async fn wait_followed(server: &Server) -> Result<()> {
    for workspace in 0..WORKSPACES {
        let body = json!({ "scope": data::scope(workspace), "query": "vendors" });
        for _ in 0..600 {
            let answer = recall(server, workspace, &body).await;
            if answer
                .is_some_and(|answer| answer.pointer("/index/up_to_date") == Some(&true.into()))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    Ok(())
}

async fn measure(
    args: &Args, filled: &Path, run: usize, workload: &Workload, known: &Known, copies: usize,
) -> Result<Measurement> {
    let dir = copy_to_disk(filled, &args.work_dir)?;
    // Without an embedding provider, there is no model that it could call.
    let server = Arc::new(Server::start(&args.server, dir.path())?);
    server.wait_searchable().await?;
    let known = Arc::new(Mutex::new(known.clone()));
    let seed = SEED + 1_000 + run as u64;
    let (shared, said) = (Arc::clone(&server), Arc::clone(&known));
    let start = Instant::now();
    let done = paced(workload.requests, REQUESTS_PER_SECOND, move |index, due| {
        let (server, known) = (Arc::clone(&shared), Arc::clone(&said));
        async move { request(&server, &known, seed, index, due).await }
    })
    .await?;
    let seconds = start.elapsed().as_secs_f64();
    let peak_rss_kib = server.peak_rss_kib()?;
    let known = known.lock().unwrap_or_else(PoisonError::into_inner).clone();
    wait_followed(&server).await?;
    let mut unsupported_claims = 0;
    for workspace in 0..WORKSPACES {
        unsupported_claims += count_unsupported(&server, workspace, &known).await?;
    }
    let unsupported_policies = count_wrong_policies(&server, &known).await?;
    Ok(Measurement {
        claims: known.len(),
        unsupported_claims,
        policies: POLICIES,
        unsupported_policies,
        seconds,
        peak_rss_kib,
        ..summarize(run, workload, copies, done)
    })
}

pub async fn run(
    args: &Args, results: &mut Vec<Measurement>, decided: &mut Vec<Decided>,
) -> Result<()> {
    let workload = if args.full { &FULL } else { &SHORT };
    let filled = tempfile::tempdir_in(&args.fill_dir)?;
    let (known, copies) = fill(filled.path(), workload)?;
    // Builds the index once for all runs.
    Server::start(&args.server, filled.path())?.wait_searchable().await?;
    for run in 0..workload.runs {
        results.push(measure(args, filled.path(), run, workload, &known, copies).await?);
    }
    *decided = learned::run(args).await?;
    Ok(())
}

pub fn metrics(runs: &[Measurement], decided: &[Decided]) -> Value {
    let sum = |of: fn(&Measurement) -> usize| runs.iter().map(of).sum::<usize>();
    let [repeated, avoided] = learned::changes(decided);
    json!({
        "belief_runs": runs.len(),
        "belief_recall_p95_ms": median(runs.iter().map(|run| run.recall.p95)),
        "capture_p95_ms": median(runs.iter().map(|run| run.capture.p95)),
        "stale_answers": sum(|run| run.stale),
        "belief_errors": sum(|run| run.errors),
        "unsupported_claims": sum(|run| run.unsupported_claims),
        "unsupported_policies": sum(|run| run.unsupported_policies),
        "split_queries": decided.len(),
        "repeated_rejection_change_upper": repeated.upper,
        "wrongly_avoided_change_upper": avoided.upper,
        // By construction: the server is started without a provider, and has no other model.
        "model_calls": 0,
    })
}

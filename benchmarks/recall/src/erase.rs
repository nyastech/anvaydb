//! V10a: erasures while events are captured and recalled.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anvay_core::{
    Action, Cardinality, Claim, Content, Grant, Principal, ScopePath, Span, Timestamp,
};
use anvay_storage::{FactChange, FactRequest, Identity, Store};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::time::{Instant, sleep, sleep_until};
use uuid::Uuid;

use crate::data::{self, Random, WORKSPACES};
use crate::server::{CLIENTS, HANG_TIMEOUT, Server, paced_while};
use crate::{Args, Result, SEED, Times, copy_to_disk, largest, median, milliseconds, percentile};

/// Of these, one in five is a capture.
const REQUESTS_PER_SECOND: u32 = 25;
/// The pause from the start of one erasure to that of the next.
const PAUSE: Duration = Duration::from_millis(250);
/// One event in so many has a fact that rests on it alone.
pub const PER_FACT: usize = 5;
/// Of a large erasure, this many events are looked for afterwards.
const LOOKED_FOR: usize = 20;
/// Workspace 0 has enough events for the largest erasure, and the next ones for the
/// middle size.
const MIDDLE: std::ops::Range<usize> = 1..21;

struct Workload {
    runs: usize,
    events: usize,
    sizes: [usize; 3],
    erasures: [usize; 3],
}

const FULL: Workload =
    Workload { runs: 5, events: 100_000, sizes: [1, 100, 10_000], erasures: [200, 20, 1] };
const SHORT: Workload =
    Workload { runs: 1, events: 4_000, sizes: [1, 10, 400], erasures: [20, 4, 1] };

#[derive(Serialize)]
struct Group {
    size: usize,
    /// How long each request took.
    erase_ms: Vec<f64>,
    /// From each acknowledgement until no file had the data.
    complete_s: Vec<f64>,
}

#[derive(Serialize)]
pub struct Measurement {
    run: usize,
    events: usize,
    facts: usize,
    scopes: usize,
    clients: usize,
    groups: Vec<Group>,
    recalls: usize,
    recall: Times,
    captures: usize,
    capture: Times,
    /// How often something erased was looked for after its acknowledgement.
    looked_for: usize,
    /// How often it was found, by these or by the recalls.
    visible: usize,
    errors: usize,
    seconds: f64,
    peak_rss_kib: u64,
}

pub struct Event {
    pub number: usize,
    pub id: Uuid,
}

/// The events of each workspace.
pub type Events = Vec<Vec<Event>>;
/// When each erasure of an event was acknowledged.
type Gone = Mutex<HashMap<String, Instant>>;

enum Done {
    Capture { time: Duration, correct: bool },
    Recall { time: Duration, correct: bool, visible: usize },
}

/// A word that only this event has.
pub fn name(number: usize) -> String {
    format!("event{number}n")
}

fn grant_all(store: &Store, callers: &[Identity]) -> Result<()> {
    for workspace in 0..WORKSPACES {
        for action in [Action::Decide, Action::Erase] {
            let grant = Grant {
                principal: Principal::parse("agent:bench")?,
                scope: ScopePath::parse(&data::scope(workspace))?,
                action,
                expires_at: None,
                revoked: false,
            };
            store.put_grant(data::caller(callers, workspace)?.tenant(), &grant)?;
        }
    }
    Ok(())
}

fn fact(event: &Event, workspace: usize) -> Result<FactRequest> {
    Ok(FactRequest {
        scope: ScopePath::parse(&data::scope(workspace))?,
        claim: Claim {
            subject: name(event.number),
            predicate: "state".into(),
            qualifiers: [].into(),
        },
        change: FactChange::Record {
            value: json!(data::marker(workspace)),
            valid: Span { from: Timestamp::from_micros(0), to: None },
            verified: true,
            cardinality: Cardinality::One,
        },
        sources: vec![event.id],
        reason: None,
        idempotency_key: None,
    })
}

pub async fn fill(program: &Path, dir: &Path, count: usize) -> Result<Events> {
    let (store, callers) = data::store(dir)?;
    grant_all(&store, &callers)?;
    let mut random = Random::new(SEED + 3);
    let mut events: Events = (0..WORKSPACES).map(|_| Vec::new()).collect();
    for number in 0..count {
        let workspace = random.skewed(WORKSPACES);
        let words = 10 + random.below(40);
        let words = data::words(&mut random, words);
        let text = format!("{words} {} {}", data::marker(workspace), name(number));
        let request = data::request(Content::Text { text }, workspace, i64::try_from(number)?)?;
        let caller = data::caller(&callers, workspace)?;
        let clock = || Timestamp::from_micros(0);
        let event = Event { number, id: store.capture(caller, &request, clock)?.event_id };
        if number % PER_FACT == 0 {
            store.change_fact(caller, &fact(&event, workspace)?, clock)?;
        }
        events.get_mut(workspace).ok_or("no such workspace")?.push(event);
    }
    if events.iter().any(Vec::is_empty) {
        return Err("a workspace has no events".into());
    }
    drop(store);
    Server::start(program, dir)?.wait_searchable().await?;
    Ok(events)
}

/// What each erasure takes: its group, workspace and events. Every event comes once.
fn plan<'a>(workload: &Workload, events: &'a Events) -> Result<Vec<(usize, usize, &'a [Event])>> {
    let [small, middle, _] = workload.erasures;
    let places = [
        (0..small).map(|n| MIDDLE.end + n % (WORKSPACES - MIDDLE.end)).collect::<Vec<_>>(),
        (0..middle).map(|n| MIDDLE.start + n % MIDDLE.len()).collect(),
        vec![0],
    ];
    let mut used = vec![0; WORKSPACES];
    let mut plan = Vec::new();
    for (group, (workspaces, size)) in places.into_iter().zip(workload.sizes).enumerate() {
        let count = workspaces.len();
        for (n, workspace) in workspaces.into_iter().enumerate() {
            let from = used.get_mut(workspace).ok_or("no such workspace")?;
            let chosen = events.get(workspace).and_then(|events| events.get(*from..*from + size));
            *from += size;
            // The sizes are mixed evenly, with the largest in the middle.
            plan.push(((2 * n + 1) * small / count, group, workspace, chosen.ok_or("too few")?));
        }
    }
    plan.sort_by_key(|(place, ..)| *place);
    Ok(plan.into_iter().map(|(_, group, workspace, chosen)| (group, workspace, chosen)).collect())
}

fn ids(answer: &Value) -> Vec<&str> {
    let events = answer.pointer("/layers/events").and_then(Value::as_array);
    events.into_iter().flatten().filter_map(|event| event.get("id")?.as_str()).collect()
}

/// `None` if the request failed.
async fn recall(server: &Server, workspace: usize, query: &str) -> Option<Value> {
    let body = json!({
        "scope": data::scope(workspace), "query": query, "include": ["events", "facts"],
    });
    let response = server.post(workspace, "/v1/recall", &body).await.ok()?;
    if response.status() != 200 {
        return None;
    }
    response.json().await.ok()
}

async fn request(
    server: &Server, gone: &Gone, seed: u64, index: usize, due: Instant,
) -> Result<Done> {
    let mut random = Random::new(seed ^ (index as u64) << 20);
    let workspace = random.skewed(WORKSPACES);
    if index % 5 == 4 {
        let content = serde_json::to_value(data::content(&mut random, workspace))?;
        let correct = server.capture(workspace, &content).await.is_ok();
        return Ok(Done::Capture { time: due.elapsed(), correct });
    }
    let words = 1 + random.below(8);
    let query = data::words(&mut random, words);
    let sent = Instant::now();
    let answer = recall(server, workspace, &query).await;
    let time = due.elapsed();
    let gone = gone.lock().unwrap_or_else(PoisonError::into_inner);
    let early = |id: &&str| gone.get(*id).is_some_and(|acknowledged| *acknowledged < sent);
    let visible = answer.as_ref().map_or(0, |answer| ids(answer).into_iter().filter(early).count());
    drop(gone);
    Ok(Done::Recall { time, correct: answer.is_some(), visible })
}

/// Looks for an event by its ID, for its fact by a question, and for both by a search.
/// Returns whether each found it, or `None` if a request failed.
pub async fn look(server: &Server, workspace: usize, event: &Event) -> Result<Option<[bool; 4]>> {
    let id = event.id.to_string();
    let looked = server.get(workspace, &format!("/v1/events/{id}")).await?.status().as_u16();
    let question = json!({ "scope": data::scope(workspace), "subject": name(event.number) });
    let asked = server.post(workspace, "/v1/facts/ask", &question).await?;
    let recalled = recall(server, workspace, &name(event.number)).await;
    let (true, 200, Some(recalled)) =
        (matches!(looked, 200 | 404), asked.status().as_u16(), recalled)
    else {
        return Ok(None);
    };
    let answer: Value = asked.json().await?;
    let some = |list: Option<&Value>| list.and_then(Value::as_array).is_none_or(|l| !l.is_empty());
    let subject = format!("\"{}\"", name(event.number));
    let facts = recalled.pointer("/layers/facts").map_or_default(Value::to_string);
    Ok(Some([
        looked == 200,
        some(answer.get("claims")),
        ids(&recalled).contains(&id.as_str()),
        facts.contains(&subject),
    ]))
}

/// How many of the ways found it.
pub fn times(found: [bool; 4]) -> usize {
    found.into_iter().filter(|found| *found).count()
}

struct Erasing {
    groups: Vec<Group>,
    looked_for: usize,
    visible: usize,
    errors: usize,
}

/// Erasures that are not complete: group, workspace, ID and time of acknowledgement.
type Waiting = Vec<(usize, usize, String, Instant)>;

impl Erasing {
    fn new(workload: &Workload) -> Self {
        let group = |size| Group { size, erase_ms: Vec::new(), complete_s: Vec::new() };
        let groups = workload.sizes.map(group).into();
        Self { groups, looked_for: 0, visible: 0, errors: 0 }
    }

    fn group(&mut self, place: usize) -> Result<&mut Group> {
        Ok(self.groups.get_mut(place).ok_or("no such group")?)
    }

    /// Returns the ID of the erasure and when it was acknowledged, or `None` if it was
    /// not done as asked.
    async fn send(
        &mut self, server: &Server, group: usize, workspace: usize, chosen: &[Event],
    ) -> Result<Option<(String, Instant)>> {
        let list: Vec<Uuid> = chosen.iter().map(|event| event.id).collect();
        let body = json!({ "scope": data::scope(workspace), "event_ids": list });
        let start = Instant::now();
        let response = server.post(workspace, "/v1/events/erase", &body).await?;
        let status = response.status();
        let reply: Value = response.json().await?;
        let acknowledged = Instant::now();
        self.group(group)?.erase_ms.push(milliseconds(acknowledged - start));
        let id = reply.pointer("/erasures/0").and_then(Value::as_str).unwrap_or_default();
        let erased = reply.get("erased").and_then(Value::as_u64);
        let correct = status == 202 && erased == Some(chosen.len() as u64);
        self.errors += usize::from(!correct);
        Ok(correct.then(|| (id.to_owned(), acknowledged)))
    }

    async fn look_for(
        &mut self, server: &Server, workspace: usize, chosen: &[Event],
    ) -> Result<()> {
        for event in chosen.iter().step_by(chosen.len().div_ceil(LOOKED_FOR)) {
            self.looked_for += 1;
            match look(server, workspace, event).await? {
                Some(found) => self.visible += times(found),
                None => self.errors += 1,
            }
        }
        Ok(())
    }
}

/// Sends the erasures one after another, and then waits until all are complete.
async fn erase(
    server: &Server, gone: &Gone, workload: &Workload, events: &Events,
) -> Result<Erasing> {
    let mut erasing = Erasing::new(workload);
    let mut waiting = Waiting::new();
    let mut due = Instant::now();
    for (group, workspace, chosen) in plan(workload, events)? {
        sleep_until(due).await;
        due = due.max(Instant::now()) + PAUSE;
        let sent = erasing.send(server, group, workspace, chosen).await?;
        let Some((id, acknowledged)) = sent else { continue };
        waiting.push((group, workspace, id, acknowledged));
        let entries = chosen.iter().map(|event| (event.id.to_string(), acknowledged));
        gone.lock().unwrap_or_else(PoisonError::into_inner).extend(entries);
        erasing.look_for(server, workspace, chosen).await?;
        complete(server, &mut erasing, &mut waiting).await?;
    }
    let end = Instant::now() + 10 * HANG_TIMEOUT;
    while !waiting.is_empty() {
        if Instant::now() > end {
            return Err("an erasure never completed".into());
        }
        sleep(PAUSE).await;
        complete(server, &mut erasing, &mut waiting).await?;
    }
    Ok(erasing)
}

/// Takes those that are complete from `waiting`.
async fn complete(server: &Server, erasing: &mut Erasing, waiting: &mut Waiting) -> Result<()> {
    let mut left = Vec::new();
    for (group, workspace, id, acknowledged) in waiting.drain(..) {
        let response = server.get(workspace, &format!("/v1/erasures/{id}")).await?;
        let state: Value = response.json().await?;
        if state.get("status").and_then(Value::as_str) == Some("complete") {
            let times = erasing.group(group)?;
            times.complete_s.push(acknowledged.elapsed().as_secs_f64());
        } else {
            left.push((group, workspace, id, acknowledged));
        }
    }
    *waiting = left;
    Ok(())
}

fn summarize(run: usize, workload: &Workload, erasing: Erasing, done: Vec<Done>) -> Measurement {
    let Erasing { groups, looked_for, mut visible, mut errors } = erasing;
    let (mut recalls, mut captures) = (Vec::new(), Vec::new());
    for request in done {
        let correct = match request {
            Done::Capture { time, correct } => {
                captures.push(time);
                correct
            }
            Done::Recall { time, correct, visible: found } => {
                recalls.push(time);
                visible += found;
                correct
            }
        };
        errors += usize::from(!correct);
    }
    Measurement {
        run,
        events: workload.events,
        facts: workload.events.div_ceil(PER_FACT),
        scopes: WORKSPACES,
        clients: CLIENTS,
        groups,
        recalls: recalls.len(),
        recall: Times::of(recalls),
        captures: captures.len(),
        capture: Times::of(captures),
        looked_for,
        visible,
        errors,
        seconds: 0.0,
        peak_rss_kib: 0,
    }
}

async fn measure(
    args: &Args, filled: &Path, run: usize, workload: &Workload, events: &Events,
) -> Result<Measurement> {
    let dir = copy_to_disk(filled, &args.work_dir)?;
    let server = Arc::new(Server::start(&args.server, dir.path())?);
    server.wait_searchable().await?;
    let gone = Arc::new(Gone::default());
    let stop = Arc::new(AtomicBool::new(false));
    let seed = SEED + 1_000 + run as u64;
    let (shared, known, stopped) = (Arc::clone(&server), Arc::clone(&gone), Arc::clone(&stop));
    let start = Instant::now();
    let load = tokio::spawn(paced_while(
        move |_| !stopped.load(Ordering::Relaxed),
        REQUESTS_PER_SECOND,
        move |index, due| {
            let (server, gone) = (Arc::clone(&shared), Arc::clone(&known));
            async move { request(&server, &gone, seed, index, due).await }
        },
    ));
    let erasing = erase(&server, &gone, workload, events).await;
    stop.store(true, Ordering::Relaxed);
    let done = load.await??;
    let seconds = start.elapsed().as_secs_f64();
    let measured = summarize(run, workload, erasing?, done);
    Ok(Measurement { seconds, peak_rss_kib: server.peak_rss_kib()?, ..measured })
}

pub async fn run(args: &Args, results: &mut Vec<Measurement>) -> Result<()> {
    let workload = if args.full { &FULL } else { &SHORT };
    let filled = tempfile::tempdir_in(&args.fill_dir)?;
    let events = fill(&args.server, filled.path(), workload.events).await?;
    for run in 0..workload.runs {
        results.push(measure(args, filled.path(), run, workload, &events).await?);
    }
    Ok(())
}

fn p95(times: &[f64]) -> f64 {
    let mut times = times.to_vec();
    times.sort_unstable_by(f64::total_cmp);
    percentile(&times, 95)
}

pub fn metrics(results: &[Measurement]) -> Value {
    let group = |place: usize| results.iter().filter_map(move |run| run.groups.get(place));
    let slowest = || group(2).flat_map(|group| group.erase_ms.iter().copied());
    let longest = || group(2).flat_map(|group| group.complete_s.iter().copied());
    json!({
        "erase_runs": results.len(),
        "erase_1_p95_ms": median(group(0).map(|group| p95(&group.erase_ms))),
        "erase_100_p95_ms": median(group(1).map(|group| p95(&group.erase_ms))),
        "erase_10000_max_ms": largest(slowest()),
        "complete_10000_max_s": largest(longest()),
        "visible_after_erasure": results.iter().map(|run| run.visible).sum::<usize>(),
        "erase_errors": results.iter().map(|run| run.errors).sum::<usize>(),
        "capture_p95_ms": median(results.iter().map(|run| run.capture.p95)),
        "recall_p95_ms": median(results.iter().map(|run| run.recall.p95)),
    })
}

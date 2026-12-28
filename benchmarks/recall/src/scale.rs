//! V05b: a million events, the load of the plan's budgets on them, and cold starts.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::time::{Instant, sleep};
use uuid::Uuid;

use crate::data::{self, Random, WORKSPACES};
use crate::hybrid::peers;
use crate::index::{self, folder_bytes};
use crate::recall::judge;
use crate::server::{CLIENTS, HANG_TIMEOUT, Server, paced};
use crate::{Args, Result, SEED, Times, largest, milliseconds, percentile};

/// Of this many requests, five are captures and two are recalls of seven scopes.
const ROUND: usize = 25;
/// One capture in so many is followed until it is found, since that takes recalls of its own.
const FOLLOWED: usize = 2 * ROUND;
const POLL: Duration = Duration::from_millis(100);

/// What the workload asks for. A short run only shows that all of it works.
struct Size {
    builds: usize,
    events: usize,
    queries: usize,
    steady: Pace,
    burst: Pace,
    starts: usize,
}

#[derive(Clone, Copy)]
struct Pace {
    seconds: usize,
    per_second: u32,
}

const FULL: Size = Size {
    builds: 3,
    events: 1_000_000,
    queries: 2_000,
    steady: Pace { seconds: 1_800, per_second: 25 },
    burst: Pace { seconds: 300, per_second: 50 },
    starts: 5,
};
const SHORT: Size = Size {
    builds: 1,
    events: 20_000,
    queries: 200,
    steady: Pace { seconds: 10, per_second: 25 },
    burst: Pace { seconds: 5, per_second: 50 },
    starts: 1,
};

/// Requests of one kind, with every time in order, so that any percentile can be checked.
#[derive(Serialize)]
struct Requests {
    count: usize,
    times: Times,
    all_ms: Vec<f64>,
}

impl Requests {
    fn of(times: Vec<Duration>) -> Self {
        // Whole microseconds are exact enough, and keep the report small.
        let whole = |time: Duration| Duration::new(time.as_secs(), time.subsec_micros() * 1_000);
        let times: Vec<Duration> = times.into_iter().map(whole).collect();
        let all_ms = times.iter().copied().map(milliseconds).collect();
        Self { count: times.len(), times: Times::of(times), all_ms }
    }
}

#[derive(Serialize)]
struct Load {
    seconds: usize,
    requests_per_second: u32,
    recall: Requests,
    batch: Requests,
    capture: Requests,
    /// From when a capture was due to a recall that finds it.
    visible: Requests,
    failed: usize,
    /// Followed, but not found in time, or a recall for it failed.
    never_visible: usize,
    unauthorized: usize,
    results: usize,
    server_cpu_s: f64,
}

#[derive(Serialize)]
struct Start {
    /// From the start of the program to the answer of a recall that finds something.
    searchable_s: f64,
    /// The first recalls after that, in order.
    first: Requests,
    /// Results of all these recalls from another workspace or tenant.
    unauthorized: usize,
}

#[derive(Serialize)]
struct Measurement {
    events: usize,
    steady: Load,
    burst: Load,
    starts: Vec<Start>,
    captured: usize,
    /// Acknowledged, but not there after the server was killed.
    lost: usize,
    looked_for: usize,
    /// Not found by a word that only this event has, or not exactly once.
    wrongly_found: usize,
    store_bytes_before: u64,
    store_bytes_after: u64,
    peak_rss_kib: u64,
}

#[derive(Default, Serialize)]
pub struct Report {
    builds: Vec<index::Measurement>,
    scale: Option<Measurement>,
}

/// An event that the server has acknowledged.
struct Captured {
    workspace: usize,
    id: Uuid,
    /// Only in this event, if it is one that is looked for.
    word: Option<String>,
}

enum Done {
    Capture { time: Duration, event: Captured, visible: Option<Duration> },
    Recall { time: Duration, is_batch: bool, found: (usize, usize) },
    Failed,
}

/// How often a recall has the event, and how many others.
async fn finds(server: &Server, event: &Captured, word: &str) -> Result<(usize, usize)> {
    let found = server.recall(event.workspace, word).await?.ok_or("a recall was not answered")?;
    let id = event.id.to_string();
    let is_it = |found: &&Value| found.get("id").and_then(Value::as_str) == Some(&id);
    // What says that it is from elsewhere counts as another.
    let foreign = judge(&found, event.workspace).1;
    let times = found.iter().filter(is_it).count().saturating_sub(foreign);
    Ok((times, found.len() - times))
}

async fn capture(server: &Server, random: &mut Random, unique: Option<String>) -> Result<Captured> {
    let workspace = random.skewed(WORKSPACES);
    let content = unique.as_ref().map_or_else(
        || Ok(serde_json::to_value(data::content(random, workspace))?),
        |word| {
            Ok::<_, crate::Failure>(
                json!({ "kind": "text", "text": format!("{word} {}", data::marker(workspace)) }),
            )
        },
    )?;
    let id = server.capture(workspace, &content).await?;
    Ok(Captured { workspace, id, word: unique })
}

async fn send_event(
    server: &Server, random: &mut Random, unique: Option<String>, due: Instant,
) -> Done {
    let Ok(event) = capture(server, random, unique).await else { return Done::Failed };
    let (time, mut visible) = (due.elapsed(), None);
    if let Some(word) = &event.word {
        while visible.is_none() && due.elapsed() < HANG_TIMEOUT {
            match finds(server, &event, word).await {
                Ok((0, 0)) => sleep(POLL).await,
                Ok((1, 0)) => visible = Some(due.elapsed()),
                // It was not answered, or with something that does not have the word.
                _ => break,
            }
        }
    }
    Done::Capture { time, event, visible }
}

async fn request(server: &Server, seed: u64, index: usize, due: Instant) -> Done {
    let mut random = Random::new(seed ^ (index as u64) << 20);
    if index % 5 == 4 {
        let unique = (index % FOLLOWED == 4).then(|| format!("unique{seed}n{index}"));
        return send_event(server, &mut random, unique, due).await;
    }
    let workspace = random.skewed(WORKSPACES);
    let words = 1 + random.below(8);
    let query = data::words(&mut random, words);
    let is_batch = matches!(index % ROUND, 7 | 18);
    let (workspaces, answers) = if is_batch {
        let workspaces = peers(&mut random, workspace);
        let answers = server.ask_batch(&workspaces, &query).await;
        (workspaces, answers)
    } else {
        let answer = server.ask(workspace, &query).await;
        (vec![workspace], answer.map(|answer| answer.map(|answer| vec![answer])))
    };
    let time = due.elapsed();
    let Ok(Some(answers)) = answers else { return Done::Failed };
    let judged = answers.iter().zip(&workspaces).map(|(answer, of)| judge(&answer.events, *of));
    let found = judged.fold((0, 0), |all, one| (all.0 + one.0, all.1 + one.1));
    Done::Recall { time, is_batch, found }
}

/// All that came of the requests of one load.
#[derive(Default)]
struct Tally {
    recalls: Vec<Duration>,
    batches: Vec<Duration>,
    captures: Vec<Duration>,
    visible: Vec<Duration>,
    failed: usize,
    never_visible: usize,
    unauthorized: usize,
    results: usize,
    events: Vec<Captured>,
}

impl Tally {
    fn add(&mut self, done: Done) {
        match done {
            Done::Failed => self.failed += 1,
            Done::Capture { time, event, visible } => {
                self.captures.push(time);
                self.never_visible += usize::from(event.word.is_some() && visible.is_none());
                self.visible.extend(visible);
                self.events.push(event);
            }
            Done::Recall { time, is_batch, found: (count, foreign) } => {
                let times = if is_batch { &mut self.batches } else { &mut self.recalls };
                times.push(time);
                self.results += count;
                self.unauthorized += foreign;
            }
        }
    }
}

async fn load(server: &Arc<Server>, pace: Pace, seed: u64) -> Result<(Load, Vec<Captured>)> {
    let Pace { seconds, per_second } = pace;
    let before = server.cpu_seconds()?;
    let shared = Arc::clone(server);
    let done = paced(seconds * per_second as usize, per_second, move |index, due| {
        let server = Arc::clone(&shared);
        async move { Ok(request(&server, seed, index, due).await) }
    })
    .await?;
    let server_cpu_s = server.cpu_seconds()? - before;
    let mut tally = Tally::default();
    for done in done {
        tally.add(done);
    }
    let Tally {
        recalls,
        batches,
        captures,
        visible,
        failed,
        never_visible,
        unauthorized,
        results,
        events,
    } = tally;
    let load = Load {
        seconds,
        requests_per_second: per_second,
        recall: Requests::of(recalls),
        batch: Requests::of(batches),
        capture: Requests::of(captures),
        visible: Requests::of(visible),
        failed,
        never_visible,
        unauthorized,
        results,
        server_cpu_s,
    };
    Ok((load, events))
}

/// Takes the files of a folder out of the cache of the system.
fn forget(dir: &Path) -> Result<()> {
    if !Command::new("sync").arg("-f").arg(dir).status()?.success() {
        return Err("the files were not written to the disk".into());
    }
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            forget(&path)?;
            continue;
        }
        // Without anything to read, this only drops the whole file.
        let mut dropped = Command::new("dd");
        dropped.args(["iflag=nocache", "count=0", "status=none"]);
        if !dropped.arg(format!("if={}", path.display())).status()?.success() {
            return Err(format!("{} is still in the cache", path.display()).into());
        }
    }
    Ok(())
}

/// Starts the server on files that are not in the cache.
async fn start(args: &Args, dir: &Path, seed: u64) -> Result<(Server, Start)> {
    forget(dir)?;
    let started = Instant::now();
    let server = Server::start(&args.server, dir)?;
    server.wait_searchable().await?;
    // Only this has to read events. Most workspaces and texts have the first word.
    let found = server.recall(0, &data::word(0)).await?.unwrap_or_default();
    if found.is_empty() {
        return Err("nothing was found after a start".into());
    }
    let searchable_s = started.elapsed().as_secs_f64();
    let mut random = Random::new(seed);
    let mut unauthorized = judge(&found, 0).1;
    let mut times = Vec::new();
    for _ in 0..100 {
        let workspace = random.skewed(WORKSPACES);
        let query = data::words(&mut random, 3);
        let asked = Instant::now();
        let found = server.recall(workspace, &query).await?;
        times.push(asked.elapsed());
        unauthorized += judge(&found.ok_or("a recall after a start failed")?, workspace).1;
    }
    Ok((server, Start { searchable_s, first: Requests::of(times), unauthorized }))
}

/// How many of the events are lost, how many were searched for, and how many of those were not
/// found once.
async fn check(server: &Arc<Server>, events: Vec<Captured>) -> Result<[usize; 3]> {
    let (count, server, events) = (events.len(), Arc::clone(server), Arc::new(events));
    // Nothing is timed here, so this only has to end soon.
    let fast = u32::try_from(CLIENTS * 100)?;
    let checked = paced(count, fast, move |index, _| {
        let (server, events) = (Arc::clone(&server), Arc::clone(&events));
        async move {
            let event = events.get(index).ok_or("no such event")?;
            let path = format!("/v1/events/{}", event.id);
            let is_lost = server.get(event.workspace, &path).await?.status() != 200;
            let Some(word) = &event.word else { return Ok([usize::from(is_lost), 0, 0]) };
            let is_wrong = finds(&server, event, word).await? != (1, 0);
            Ok([usize::from(is_lost), 1, usize::from(is_wrong)])
        }
    })
    .await?;
    Ok(checked.iter().fold([0; 3], |[a, b, c], [d, e, f]| [a + d, b + e, c + f]))
}

async fn measure(args: &Args, size: &Size, dir: &TempDir) -> Result<Measurement> {
    let store_bytes_before = folder_bytes(dir.path())?;
    let server = Arc::new(Server::start(&args.server, dir.path())?);
    server.wait_searchable().await?;
    let (steady, mut events) = load(&server, size.steady, SEED + 500).await?;
    let (burst, more) = load(&server, size.burst, SEED + 501).await?;
    events.extend(more);
    let captured = events.len();
    let mut peaks = vec![server.peak_rss_kib()?];
    // Killed, since nothing it acknowledged may depend on a clean end.
    drop(server);
    let store_bytes_after = folder_bytes(dir.path())?;
    let (server, first) = start(args, dir.path(), SEED + 600).await?;
    let server = Arc::new(server);
    let [lost, looked_for, wrongly_found] = check(&server, events).await?;
    peaks.push(server.peak_rss_kib()?);
    drop(server);
    let mut starts = vec![first];
    for number in 1..size.starts {
        let (server, again) = start(args, dir.path(), SEED + 600 + number as u64).await?;
        peaks.push(server.peak_rss_kib()?);
        starts.push(again);
    }
    Ok(Measurement {
        events: size.events,
        steady,
        burst,
        starts,
        captured,
        lost,
        looked_for,
        wrongly_found,
        store_bytes_before,
        store_bytes_after,
        peak_rss_kib: peaks.into_iter().max().unwrap_or(0),
    })
}

pub async fn run(args: &Args, report: &mut Report) -> Result<()> {
    let size = if args.full { &FULL } else { &SHORT };
    let mut last = None;
    for build in 0..size.builds {
        // Each needs much room, so the one before goes first.
        drop(last.take());
        let (measured, dir) = tokio::task::block_in_place(|| {
            index::measure(&args.fill_dir, &args.work_dir, build, size.events, size.queries)
        })?;
        report.builds.push(measured);
        last = Some(dir);
    }
    report.scale = Some(measure(args, size, &last.ok_or("nothing was built")?).await?);
    Ok(())
}

pub fn metrics(report: &Report) -> Value {
    let built = index::metrics(&report.builds);
    let Some(scale) = &report.scale else { return json!({}) };
    let loads = [&scale.steady, &scale.burst];
    let p99 = |load: &Load| {
        let mut all: Vec<f64> =
            load.recall.all_ms.iter().chain(&load.batch.all_ms).copied().collect();
        all.sort_unstable_by(f64::total_cmp);
        percentile(&all, 99)
    };
    #[allow(clippy::cast_precision_loss)]
    let peak = scale.peak_rss_kib as f64 / 1024.0;
    json!({
        "scale_events": scale.events,
        "index_builds": report.builds.len(),
        "rebuild_mismatches": built.get("rebuild_mismatches"),
        "rebuild_seconds": built.get("rebuild_seconds"),
        "query_p95_ms": built.get("query_p95_ms"),
        "recall_p95_ms": scale.steady.recall.times.p95,
        "batch_p95_ms": scale.steady.batch.times.p95,
        "recall_p99_ms": p99(&scale.steady),
        "burst_p99_ms": p99(&scale.burst),
        "capture_p95_ms": scale.steady.capture.times.p95,
        "visible_p95_ms": largest(loads.map(|load| load.visible.times.p95).into_iter()),
        "failed_requests": loads.map(|load| load.failed + load.never_visible).iter().sum::<usize>(),
        "unauthorized_results": loads.map(|load| load.unauthorized).iter().sum::<usize>()
            + scale.starts.iter().map(|start| start.unauthorized).sum::<usize>(),
        "lost_events": scale.lost,
        "wrongly_found": scale.wrongly_found,
        "cold_start_s": largest(scale.starts.iter().map(|start| start.searchable_s)),
        "scale_peak_rss_mib": peak,
    })
}

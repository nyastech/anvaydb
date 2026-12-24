//! V09a: recalls and captures arriving together on a filled store.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::data::{self, Random, WORKSPACES};
use crate::server::{Server, paced};
use crate::{Args, Result, SEED, Times, copy_to_disk, median, milliseconds, percentile};

/// Of these, one in five is a capture.
const REQUESTS_PER_SECOND: u32 = 25;

#[derive(Serialize)]
pub struct Measurement {
    run: usize,
    events: usize,
    recalls: usize,
    recall: Times,
    /// Every recall's time, in order, so that the overall p99 can be checked.
    recall_ms: Vec<f64>,
    captures: usize,
    capture: Times,
    errors: usize,
    /// Results from another workspace or tenant.
    unauthorized: usize,
    results: usize,
    peak_rss_kib: u64,
}

enum Done {
    Capture(Duration),
    Recall { time: Duration, found: Option<(usize, usize)> },
}

/// How many results there are, and how many of them the caller may not see.
pub fn judge(events: &[Value], workspace: usize) -> (usize, usize) {
    let (scope, marker) = (data::scope(workspace), data::marker(workspace));
    let own = |event: &&Value| {
        event.get("scope").and_then(Value::as_str) == Some(&scope)
            && event
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| text.contains(marker.as_str()))
    };
    (events.len(), events.len() - events.iter().filter(own).count())
}

async fn request(server: &Server, seed: u64, index: usize, due: Instant) -> Result<Done> {
    let mut random = Random::new(seed ^ (index as u64) << 20);
    let workspace = random.skewed(WORKSPACES);
    if index % 5 == 4 {
        let content = serde_json::to_value(data::content(&mut random, workspace))?;
        server.capture(workspace, &content).await?;
        return Ok(Done::Capture(due.elapsed()));
    }
    let words = 1 + random.below(8);
    let query = data::words(&mut random, words);
    let found = server.recall(workspace, &query).await.unwrap_or(None);
    let time = due.elapsed();
    Ok(Done::Recall { time, found: found.map(|events| judge(&events, workspace)) })
}

fn summarize(run: usize, events: usize, done: Vec<Done>, peak_rss_kib: u64) -> Measurement {
    let (mut recalls, mut captures) = (Vec::new(), Vec::new());
    let [mut errors, mut unauthorized, mut results] = [0; 3];
    for request in done {
        match request {
            Done::Capture(time) => captures.push(time),
            Done::Recall { time, found } => {
                recalls.push(time);
                match found {
                    Some((count, foreign)) => {
                        results += count;
                        unauthorized += foreign;
                    }
                    None => errors += 1,
                }
            }
        }
    }
    Measurement {
        run,
        events,
        recalls: recalls.len(),
        recall_ms: recalls.iter().copied().map(milliseconds).collect(),
        recall: Times::of(recalls),
        captures: captures.len(),
        capture: Times::of(captures),
        errors,
        unauthorized,
        results,
        peak_rss_kib,
    }
}

async fn measure(
    args: &Args, filled: &Path, run: usize, events: usize, requests: usize,
) -> Result<Measurement> {
    let dir = copy_to_disk(filled, &args.work_dir)?;
    let server = Arc::new(Server::start(&args.server, dir.path())?);
    server.wait_searchable().await?;
    let (shared, seed) = (Arc::clone(&server), SEED + 100 + run as u64);
    let done = paced(requests, REQUESTS_PER_SECOND, move |index, due| {
        let server = Arc::clone(&shared);
        async move { request(&server, seed, index, due).await }
    })
    .await?;
    Ok(summarize(run, events, done, server.peak_rss_kib()?))
}

/// Fills one store, which every run starts from, and lets a server index it.
async fn fill(program: &Path, dir: &Path, events: usize) -> Result<()> {
    let (store, callers) = data::store(dir)?;
    let mut random = Random::new(SEED);
    for n in 0..events {
        data::capture(&store, &callers, &mut random, n)?;
    }
    drop(store);
    Server::start(program, dir)?.wait_searchable().await
}

pub async fn run(args: &Args, results: &mut Vec<Measurement>) -> Result<()> {
    let (runs, events, requests) = if args.full { (5, 100_000, 2_500) } else { (1, 2_000, 250) };
    let filled = tempfile::tempdir_in(&args.fill_dir)?;
    fill(&args.server, filled.path(), events).await?;
    for run in 0..runs {
        results.push(measure(args, filled.path(), run, events, requests).await?);
    }
    Ok(())
}

pub fn metrics(results: &[Measurement]) -> Value {
    let mut all: Vec<f64> = results.iter().flat_map(|run| run.recall_ms.iter().copied()).collect();
    all.sort_unstable_by(f64::total_cmp);
    json!({
        "recall_runs": results.len(),
        "recall_requests": all.len(),
        "recall_p95_ms": median(results.iter().map(|run| run.recall.p95)),
        "recall_p99_ms": percentile(&all, 99),
        "recall_errors": results.iter().map(|run| run.errors).sum::<usize>(),
        "unauthorized_results": results.iter().map(|run| run.unauthorized).sum::<usize>(),
        "capture_p95_ms": median(results.iter().map(|run| run.capture.p95)),
    })
}

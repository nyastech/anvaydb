//! V09b: recalls by words and meaning, batches and captures arriving together,
//! with a provider that takes a while for each call.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anvay_storage::{Options, Store};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::data::{self, Random, WORKSPACES};
use crate::provider::{self, Embedder};
use crate::quality::{self, Quality};
use crate::recall::judge;
use crate::server::{Answer, Server, paced};
use crate::{Args, Result, SEED, Times, copy_to_disk, median, milliseconds, percentile, vectors};

/// Of six requests, four are recalls, one is a capture and one a batch.
const REQUESTS_PER_SECOND: u32 = 30;
const SCOPES: usize = 7;
pub const PROVIDER_DELAY: Duration = Duration::from_millis(100);

#[derive(Serialize)]
pub struct Measurement {
    run: usize,
    events: usize,
    recalls: usize,
    recall: Times,
    /// In order, so that the overall p99 can be checked.
    recall_ms: Vec<f64>,
    batches: usize,
    batch: Times,
    batch_ms: Vec<f64>,
    captures: usize,
    capture: Times,
    /// Failed requests, and answers for which the provider was not used.
    errors: usize,
    /// Results from another workspace or tenant.
    unauthorized: usize,
    results: usize,
    peak_rss_kib: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Recall,
    Batch,
    Capture,
}

struct Done {
    kind: Kind,
    time: Duration,
    /// The results, and how many of them the caller may not see.
    found: Option<(usize, usize)>,
}

/// A workspace and six others of its tenant.
pub fn peers(random: &mut Random, workspace: usize) -> Vec<usize> {
    let mut chosen = vec![workspace];
    while chosen.len() < SCOPES {
        let peer =
            random.below(WORKSPACES / data::TENANTS) * data::TENANTS + data::tenant(workspace);
        if !chosen.contains(&peer) {
            chosen.push(peer);
        }
    }
    chosen
}

fn judge_all(answers: &[Answer], workspaces: &[usize]) -> Option<(usize, usize)> {
    let mut sum = (0, 0);
    for (answer, workspace) in answers.iter().zip(workspaces) {
        // New captures wait for their vectors all the time.
        if !["ok", "partial"].contains(&answer.semantic.as_str()) {
            return None;
        }
        let (results, foreign) = judge(&answer.events, *workspace);
        sum = (sum.0 + results, sum.1 + foreign);
    }
    Some(sum)
}

async fn request(server: &Server, seed: u64, index: usize, due: Instant) -> Result<Done> {
    let mut random = Random::new(seed ^ (index as u64) << 20);
    let workspace = random.skewed(WORKSPACES);
    if index % 6 == 4 {
        let content = serde_json::to_value(data::content(&mut random, workspace))?;
        server.capture(workspace, &content).await?;
        return Ok(Done { kind: Kind::Capture, time: due.elapsed(), found: Some((0, 0)) });
    }
    let words = 1 + random.below(8);
    let query = data::words(&mut random, words);
    let (kind, workspaces, answers) = if index % 6 == 5 {
        let workspaces = peers(&mut random, workspace);
        let answers = server.ask_batch(&workspaces, &query).await.unwrap_or(None);
        (Kind::Batch, workspaces, answers)
    } else {
        let answer = server.ask(workspace, &query).await.unwrap_or(None);
        (Kind::Recall, vec![workspace], answer.map(|answer| vec![answer]))
    };
    let time = due.elapsed();
    Ok(Done { kind, time, found: answers.and_then(|answers| judge_all(&answers, &workspaces)) })
}

fn summarize(run: usize, events: usize, done: &[Done], peak_rss_kib: u64) -> Measurement {
    let times = |kind| -> Vec<Duration> {
        done.iter().filter(|done| done.kind == kind).map(|done| done.time).collect()
    };
    let [recalls, batches, captures] = [Kind::Recall, Kind::Batch, Kind::Capture].map(times);
    let list = |times: &[Duration]| times.iter().copied().map(milliseconds).collect();
    let found = || done.iter().filter_map(|done| done.found);
    Measurement {
        run,
        events,
        recalls: recalls.len(),
        recall_ms: list(&recalls),
        recall: Times::of(recalls),
        batches: batches.len(),
        batch_ms: list(&batches),
        batch: Times::of(batches),
        captures: captures.len(),
        capture: Times::of(captures),
        errors: done.iter().filter(|done| done.found.is_none()).count(),
        unauthorized: found().map(|(_, foreign)| foreign).sum(),
        results: found().map(|(results, _)| results).sum(),
        peak_rss_kib,
    }
}

async fn measure(
    args: &Args, filled: &Path, run: usize, events: usize, requests: usize,
) -> Result<Measurement> {
    let dir = copy_to_disk(filled, &args.work_dir)?;
    let url = provider::start(PROVIDER_DELAY).await?;
    let server = Arc::new(Server::start_with(&args.server, dir.path(), Some(&url))?);
    server.wait_searchable().await?;
    let (shared, seed) = (Arc::clone(&server), SEED + 300 + run as u64);
    let done = paced(requests, REQUESTS_PER_SECOND, move |index, due| {
        let server = Arc::clone(&shared);
        async move { request(&server, seed, index, due).await }
    })
    .await?;
    Ok(summarize(run, events, &done, server.peak_rss_kib()?))
}

pub async fn run(
    args: &Args, results: &mut Vec<Measurement>, quality: &mut Option<Quality>,
) -> Result<()> {
    *quality = Some(quality::compare(&args.fill_dir)?);
    let (runs, events, requests) = if args.full { (5, 100_000, 3_000) } else { (1, 2_000, 300) };
    let filled = tempfile::tempdir_in(&args.fill_dir)?;
    {
        let made = vectors::fill(filled.path(), events, &Embedder::default())?;
        let options = Options { vectors: true, ..Options::default() };
        vectors::store_all(&Store::open(filled.path(), options)?, &provider::space(), &made)?;
    }
    // Indexes the text once for all runs.
    Server::start(&args.server, filled.path())?.wait_searchable().await?;
    for run in 0..runs {
        results.push(measure(args, filled.path(), run, events, requests).await?);
    }
    Ok(())
}

pub fn metrics(results: &[Measurement], quality: Option<&Quality>) -> Value {
    let p99 = |times: fn(&Measurement) -> &Vec<f64>| {
        let mut all: Vec<f64> = results.iter().flat_map(times).copied().collect();
        all.sort_unstable_by(f64::total_cmp);
        percentile(&all, 99)
    };
    json!({
        "hybrid_runs": results.len(),
        "hybrid_requests": results.iter().map(|run| run.recalls).sum::<usize>(),
        "hybrid_p95_ms": median(results.iter().map(|run| run.recall.p95)),
        "hybrid_p99_ms": p99(|run| &run.recall_ms).max(p99(|run| &run.batch_ms)),
        "batch_p95_ms": median(results.iter().map(|run| run.batch.p95)),
        "hybrid_errors": results.iter().map(|run| run.errors).sum::<usize>(),
        "unauthorized_results": results.iter().map(|run| run.unauthorized).sum::<usize>(),
        "capture_p95_ms": median(results.iter().map(|run| run.capture.p95)),
        "frozen_queries": quality.map(|quality| quality.queries.len()),
        "lexical_changes": quality.map(|quality| quality.lexical_changes),
        "recall_at_10_difference_lower": quality.map(Quality::lower_bound),
    })
}

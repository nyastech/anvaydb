//! Drives a real server process through the V03a capture workload and prints
//! JSON. See `verification/V03a`.

use std::collections::BTreeMap;
use std::error::Error;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use std::{fs, thread};

use anvay_core::Timestamp;
use anvay_storage::{Options, Store};
use clap::Parser;
use reqwest::Client;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::task::JoinSet;
use tokio::time::sleep_until;
use uuid::Uuid;

/// Far above any acceptable time. A server that hangs must fail the run.
const HANG_TIMEOUT: Duration = Duration::from_secs(60);

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const SCOPE: &str = "org:demo/dept:sales/agent:prospector";

#[derive(Parser)]
struct Args {
    #[arg(long)]
    server: PathBuf,
    /// Also measure this earlier server, alternating with the candidate.
    #[arg(long, requires = "baseline_commit")]
    baseline_server: Option<PathBuf>,
    /// The commit the baseline server was built from.
    #[arg(long, requires = "baseline_server")]
    baseline_commit: Option<String>,
    /// Folder for the stores under test. It must be on a real disk.
    #[arg(long, default_value = "target/bench")]
    work_dir: PathBuf,
    /// Run the acceptance workload instead of a short development run.
    #[arg(long)]
    full: bool,
}

#[derive(Clone, Copy, Serialize)]
struct Variant {
    clients: usize,
    /// Zero sends as fast as the clients can.
    writes_per_second: u32,
    /// Percentage of requests that repeat the previous one.
    duplicate_percent: usize,
    requests: usize,
    warmup: usize,
}

#[derive(Serialize)]
struct Measurement {
    variant: Variant,
    run: usize,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    attempts_per_second: f64,
    logical_events_per_second: f64,
    peak_rss_kib: u64,
    /// WAL bytes from the measured requests only, or null if the WAL rotated.
    wal_bytes: Option<u64>,
}

struct Server {
    child: Child,
    base: String,
}

impl Server {
    fn start(program: &Path, dir: &Path) -> Result<Self> {
        let child = Command::new(program)
            .args(["serve", "--listen", "127.0.0.1:0", "--profile", "demo", "--data-dir"])
            .arg(dir)
            .env("ANVAY_DEMO_TOKEN", TOKEN)
            .stdout(Stdio::piped())
            .spawn()?;
        // Owned from here on, so any failure below also stops the process.
        let mut server = Self { child, base: String::new() };
        let output = server.child.stdout.take().ok_or("no stdout")?;
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let mut line = String::new();
            let read = BufReader::new(output).read_line(&mut line);
            sender.send(read.map(|_| line))
        });
        let line = receiver.recv_timeout(HANG_TIMEOUT).map_err(|_| "server hung at startup")??;
        let base = line.trim().strip_prefix("listening on ").ok_or("server did not start")?;
        base.clone_into(&mut server.base);
        Ok(server)
    }

    fn peak_rss_kib(&self) -> Result<u64> {
        let status = fs::read_to_string(format!("/proc/{}/status", self.child.id()))?;
        let line = status.lines().find(|line| line.starts_with("VmHWM:")).ok_or("no VmHWM")?;
        Ok(line.split_whitespace().nth(1).ok_or("no VmHWM value")?.parse()?)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// With 50% duplicates, requests 2n and 2n+1 share a key and a body.
const fn logical_id(index: usize, duplicate_percent: usize) -> usize {
    if duplicate_percent == 0 { index } else { index / 2 }
}

fn body(id: usize) -> Value {
    let content = if id.is_multiple_of(2) {
        json!({ "kind": "text", "text": format!("Rejected lead {id}: directory listing.") })
    } else {
        json!({ "kind": "json", "data": { "lead": id, "verdict": "rejected" } })
    };
    json!({
        "scope": SCOPE,
        "modality": "feedback",
        "content": content,
        "context": { "observed_at": "2026-12-23T06:00:00Z", "labels": ["review"] },
        "idempotency_key": format!("key-{id}"),
    })
}

/// What one accepted request returned.
struct Reply {
    latency: Duration,
    id: usize,
    event_id: String,
}

/// One client. A paced request's latency starts when it was due, so a slow
/// server cannot hide the wait it causes.
async fn client(
    http: Client, url: String, variant: Variant, next: Arc<AtomicUsize>, range: (usize, usize),
    start: Instant,
) -> Result<Vec<Reply>> {
    let mut replies = Vec::new();
    loop {
        let index = next.fetch_add(1, Ordering::Relaxed);
        if index >= range.1 {
            return Ok(replies);
        }
        let mut due = Instant::now();
        if variant.writes_per_second > 0 {
            let offset = u32::try_from(index - range.0)?;
            due = start + Duration::from_secs(1) * offset / variant.writes_per_second;
            sleep_until(due.into()).await;
        }
        let id = logical_id(index, variant.duplicate_percent);
        let response = http.post(&url).bearer_auth(TOKEN).json(&body(id)).send().await?;
        let status = response.status();
        let bytes = response.bytes().await?;
        let latency = due.elapsed();
        if status != 202 {
            return Err(format!("capture returned {status}").into());
        }
        let captured: Value = serde_json::from_slice(&bytes)?;
        let event_id =
            captured.get("event_id").and_then(Value::as_str).ok_or("no event_id")?.to_owned();
        replies.push(Reply { latency, id, event_id });
    }
}

/// Every logical request must have exactly one event, and every event exactly
/// one logical request. Otherwise the server lost or duplicated something.
fn check_events<'a>(replies: impl Iterator<Item = &'a Reply>) -> Result<BTreeMap<usize, &'a str>> {
    let (mut events, mut requests) = (BTreeMap::new(), BTreeMap::new());
    for Reply { id, event_id, .. } in replies {
        if *events.entry(*id).or_insert(event_id.as_str()) != event_id {
            return Err(format!("request {id} created more than one event").into());
        }
        if *requests.entry(event_id).or_insert(id) != id {
            return Err(format!("event {event_id} was returned for different requests").into());
        }
    }
    Ok(events)
}

/// Reopens the store and requires exactly the acknowledged events, each with
/// the content that was sent.
fn check_stored(dir: &Path, acknowledged: &BTreeMap<usize, &str>) -> Result<()> {
    let store = Store::open(dir, Options::default())?;
    let now = Timestamp::from_micros(0); // Demo access never expires.
    let identity = store.authenticate(TOKEN, now)?;
    let counts = store.record_counts(identity.tenant())?;
    let expected = acknowledged.len();
    if [counts.events, counts.receipts, counts.jobs, counts.changes] != [expected; 4] {
        return Err(format!("{expected} events acknowledged, but {counts:?} stored").into());
    }
    for (id, event_id) in acknowledged {
        let event = store.event(&identity, Uuid::parse_str(event_id)?, || now)?;
        let content = event.map(|event| serde_json::to_value(event.request.content)).transpose()?;
        if content.as_ref() != body(*id).get("content") {
            return Err(format!("request {id} was lost or changed").into());
        }
    }
    Ok(())
}

fn percentile(sorted: &[Duration], percent: usize) -> f64 {
    let rank = (sorted.len() * percent).div_ceil(100).max(1) - 1;
    sorted.get(rank).map_or(f64::NAN, |value| value.as_secs_f64() * 1_000.0)
}

/// Syncing costs nothing in memory, so results from there would mean nothing.
fn require_real_disk(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    let output = Command::new("stat").args(["-f", "-c", "%T"]).arg(dir).output()?;
    let kind = String::from_utf8(output.stdout)?;
    if !output.status.success() || matches!(kind.trim(), "tmpfs" | "ramfs") {
        return Err(format!("{} is not on a real disk", dir.display()).into());
    }
    Ok(())
}

/// The size of each live WAL file.
fn wal_files(dir: &Path) -> Result<BTreeMap<PathBuf, u64>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(dir.join("db"))? {
        let entry = entry?;
        if entry.path().extension().is_some_and(|extension| extension == "log") {
            files.insert(entry.path(), entry.metadata()?.len());
        }
    }
    Ok(files)
}

/// Bytes appended between two listings. Unknown if a file was added or removed,
/// because a rotated file's final size cannot be read afterwards.
fn wal_growth(before: &BTreeMap<PathBuf, u64>, after: &BTreeMap<PathBuf, u64>) -> Option<u64> {
    let same = before.keys().eq(after.keys());
    same.then(|| after.values().sum::<u64>().saturating_sub(before.values().sum()))
}

/// Sends requests `range.0..range.1` and returns the replies and the time taken.
async fn load(
    http: &Client, url: &str, variant: Variant, range: (usize, usize),
) -> Result<(Vec<Reply>, f64)> {
    let next = Arc::new(AtomicUsize::new(range.0));
    let start = Instant::now();
    let mut clients = JoinSet::new();
    for _ in 0..variant.clients {
        let next = Arc::clone(&next);
        clients.spawn(client(http.clone(), url.to_owned(), variant, next, range, start));
    }
    let mut replies = Vec::new();
    while let Some(finished) = clients.join_next().await {
        replies.extend(finished??);
    }
    Ok((replies, start.elapsed().as_secs_f64()))
}

async fn measure(
    server: &Path, work_dir: &Path, variant: Variant, run: usize, candidate: bool,
) -> Result<Measurement> {
    let dir = tempfile::tempdir_in(work_dir)?;
    let server = Server::start(server, dir.path())?;
    let http = Client::builder().timeout(HANG_TIMEOUT).build()?;
    let url = format!("{}/v1/experience?wait=captured", server.base);
    // Warm-up finishes first, so latency and throughput cover the same requests.
    let (warmup, _) = load(&http, &url, variant, (0, variant.warmup)).await?;
    let end = variant.warmup + variant.requests;
    let wal_before = wal_files(dir.path())?;
    let (replies, elapsed) = load(&http, &url, variant, (variant.warmup, end)).await?;
    let acknowledged = check_events(warmup.iter().chain(&replies))?;
    let mut latencies: Vec<Duration> = replies.iter().map(|reply| reply.latency).collect();
    latencies.sort_unstable();
    let first = logical_id(variant.warmup, variant.duplicate_percent);
    let logical = logical_id(end - 1, variant.duplicate_percent) + 1 - first;
    let measurement = Measurement {
        variant,
        run,
        p50_ms: percentile(&latencies, 50),
        p95_ms: percentile(&latencies, 95),
        p99_ms: percentile(&latencies, 99),
        attempts_per_second: f64::from(u32::try_from(variant.requests)?) / elapsed,
        logical_events_per_second: f64::from(u32::try_from(logical)?) / elapsed,
        peak_rss_kib: server.peak_rss_kib()?,
        wal_bytes: wal_growth(&wal_before, &wal_files(dir.path())?),
    };
    drop(server); // SIGKILL, so nothing is flushed on the way out.
    // A baseline was checked when it was accepted, and its format may be older.
    if candidate {
        check_stored(dir.path(), &acknowledged)?;
    }
    Ok(measurement)
}

/// The figures acceptance is judged on: the median p95 of the paced runs.
/// Counts only what was measured, since a failed run is reported too.
fn reference_metrics(results: &[Measurement]) -> Value {
    let paced = results.iter().filter(|result| result.variant.writes_per_second > 0);
    let requests = paced.clone().map(|result| result.variant.requests).min();
    let mut p95: Vec<f64> = paced.map(|result| result.p95_ms).collect();
    p95.sort_unstable_by(f64::total_cmp);
    json!({
        "reference_p95_ms": p95.get(p95.len() / 2),
        "reference_requests": requests,
        "runs": p95.len(),
        "sweep_measurements": results.len(),
    })
}

/// The paced reference load, then every client count and duplicate rate.
fn sweep(full: bool, requests: usize, warmup: usize, paced: usize) -> Vec<Variant> {
    let mut variants = vec![Variant {
        clients: 16,
        writes_per_second: 5,
        duplicate_percent: 0,
        requests: paced,
        warmup: if full { warmup } else { 10 },
    }];
    for clients in [1, 8, 32] {
        for duplicate_percent in [0, 50] {
            let writes_per_second = 0;
            variants.push(Variant {
                clients,
                writes_per_second,
                duplicate_percent,
                requests,
                warmup,
            });
        }
    }
    variants
}

/// Measures the candidate, and the baseline if there is one. After an error,
/// `results` and `baseline_results` hold what was measured before it.
async fn measure_all(
    args: &Args, variants: &[Variant], runs: usize, results: &mut Vec<Measurement>,
    baseline_results: &mut Vec<Measurement>,
) -> Result<()> {
    for run in 0..runs {
        // Reversing every other run keeps drift from favouring one variant.
        let mut order = variants.to_vec();
        if run % 2 == 1 {
            order.reverse();
        }
        for variant in order {
            // The two servers also take turns going first.
            if run % 2 == 1 {
                results.push(measure(&args.server, &args.work_dir, variant, run, true).await?);
            }
            if let Some(baseline) = &args.baseline_server {
                baseline_results
                    .push(measure(baseline, &args.work_dir, variant, run, false).await?);
            }
            if run % 2 == 0 {
                results.push(measure(&args.server, &args.work_dir, variant, run, true).await?);
            }
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    require_real_disk(&args.work_dir)?;
    // These match verification/V03a/workload.toml when --full is set.
    let (runs, requests, warmup, paced) =
        if args.full { (5, 10_000, 1_000, 10_000) } else { (1, 1_000, 100, 50) };
    let variants = sweep(args.full, requests, warmup, paced);
    let (mut results, mut baseline_results) = (Vec::new(), Vec::new());
    let outcome = measure_all(&args, &variants, runs, &mut results, &mut baseline_results).await;
    // Reported even after an error, so that a failure can be recorded as evidence.
    let report = json!({
        "step": "V03a",
        "full": args.full,
        "error": outcome.as_ref().err().map(ToString::to_string),
        "metrics": reference_metrics(&results),
        "results": results,
        "baseline_commit": args.baseline_commit,
        "baseline_results": baseline_results,
    });
    writeln!(std::io::stdout(), "{}", serde_json::to_string_pretty(&report)?)?;
    outcome
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn check(replies: &[(usize, &str)]) -> bool {
        let replies: Vec<Reply> = replies
            .iter()
            .map(|(id, event)| Reply {
                latency: Duration::ZERO,
                id: *id,
                event_id: (*event).to_owned(),
            })
            .collect();
        check_events(replies.iter()).is_ok()
    }

    #[test]
    fn replies_must_pair_each_request_with_one_event() {
        assert!(check(&[(0, "a"), (1, "b"), (0, "a")]));
        assert!(!check(&[(0, "a"), (0, "b")]), "a duplicate created a second event");
        assert!(!check(&[(0, "a"), (1, "a")]), "two requests share one event");
    }

    #[test]
    fn an_acknowledged_event_missing_from_the_store_fails_the_run() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), Options::default()).unwrap();
        let actor = anvay_core::Principal::parse("agent:one").unwrap();
        store.provision(Uuid::from_u128(1), &actor, TOKEN, &[]).unwrap();
        drop(store);
        assert!(check_stored(dir.path(), &BTreeMap::new()).is_ok());
        let lost = BTreeMap::from([(0, "00000000-0000-0000-0000-000000000000")]);
        let error = check_stored(dir.path(), &lost).unwrap_err().to_string();
        assert!(error.contains("1 events acknowledged"), "{error}");
    }
}

//! Drains a job backlog with injected failures, then measures the server at its
//! reference load with workers running. Prints JSON. See `verification/V04`.

mod load;

use std::collections::HashMap;
use std::error::Error;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anvay_api::{Config, Limits, Models};
use anvay_core::{
    Action, CaptureRequest, Content, Fingerprint, Grant, JobError, JobPolicy, Modality, Principal,
    ScopePath,
};
use anvay_index::TextIndex;
use anvay_storage::{Event, Identity, JobState, Store};
use anvay_worker::{Options, Processor, Worker, now};
use clap::Parser;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::time::{Instant, sleep};
use uuid::Uuid;

use crate::load::{Arrival, Arrivals, percentile};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

const SCOPE: &str = "org:demo/ws:a";
const TENANTS: usize = 8;
/// Far above any acceptable time. A queue that never empties must fail the run.
const HANG_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Parser)]
struct Args {
    /// Folder for the stores under test. It must be on a real disk.
    #[arg(long, default_value = "target/bench")]
    work_dir: PathBuf,
    /// Run the acceptance workload instead of a short development run.
    #[arg(long)]
    full: bool,
}

#[derive(Clone, Copy)]
struct Workload {
    seed: u64,
    backlog: usize,
    /// Requests measured after the backlog is gone.
    steady: usize,
    policy: JobPolicy,
}

#[derive(Serialize)]
struct Measurement {
    run: usize,
    backlog: usize,
    /// Leases that the worker which disappeared still held.
    jobs_lost: usize,
    arrivals_during_drain: usize,
    drain_seconds: f64,
    drain_jobs_per_second: f64,
    oldest_job_age_seconds: f64,
    steady_requests: usize,
    capture_p50_ms: f64,
    capture_p95_ms: f64,
    capture_p99_ms: f64,
    lag_p50_ms: f64,
    lag_p95_ms: f64,
    lag_p99_ms: f64,
    attempts: usize,
    provider_calls: usize,
    max_attempts_per_event: usize,
    events: usize,
    unfinished_jobs: usize,
    wrong_results: usize,
}

fn text(content: &Content) -> &str {
    match content {
        Content::Text { text } => text,
        Content::Json { .. } => "",
    }
}

/// `SplitMix64`'s mixing step: a stable, well-spread hash of small numbers.
const fn mix(value: u64) -> u64 {
    let z = value.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    let z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Fails the first attempt for 20% of events and also the second for 5%.
struct Flaky {
    seed: u64,
    calls: Mutex<HashMap<Uuid, usize>>,
}

struct Provider(Arc<Flaky>);

impl Processor for Provider {
    const VERSION: u32 = 1;

    #[allow(clippy::unused_async_trait_impl)] // Nothing here needs to wait.
    async fn process(&self, event: Event) -> std::result::Result<Fingerprint, JobError> {
        let call = {
            let mut calls = self.0.calls.lock().unwrap_or_else(PoisonError::into_inner);
            *calls.entry(event.event_id).and_modify(|count| *count += 1).or_insert(1)
        };
        let number = text(&event.request.content)
            .bytes()
            .fold(0_u64, |sum, byte| sum.wrapping_mul(31).wrapping_add(u64::from(byte)));
        let share = mix(self.0.seed ^ number) % 100;
        if (call == 1 && share < 20) || (call == 2 && share < 5) {
            return Err(JobError::Unavailable);
        }
        event.request.fingerprint().map_err(|_| JobError::Unreadable)
    }
}

fn request(number: usize) -> Result<CaptureRequest> {
    Ok(CaptureRequest {
        scope: ScopePath::parse(SCOPE)?,
        modality: Modality::Feedback,
        content: Content::Text { text: format!("Rejected lead {number}: directory listing.") },
        observed_at: now(),
        labels: vec!["review".into()],
        idempotency_key: Some(format!("key-{number}")),
    })
}

fn token(tenant: usize) -> String {
    format!("{tenant:032}")
}

fn provision(store: &Store) -> Result<Vec<Identity>> {
    let principal = Principal::parse("agent:one")?;
    let scope = ScopePath::parse(SCOPE)?;
    let grants = [Action::Capture, Action::Lookup].map(|action| Grant {
        principal: principal.clone(),
        scope: scope.clone(),
        action,
        expires_at: None,
        revoked: false,
    });
    (0..TENANTS)
        .map(|tenant| {
            store.provision(Uuid::now_v7(), &principal, &token(tenant), &grants)?;
            Ok(store.authenticate(&token(tenant), now())?)
        })
        .collect()
}

/// Syncing costs nothing in memory, so results from there would mean nothing.
fn require_real_disk(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let output = Command::new("stat").args(["-f", "-c", "%T"]).arg(dir).output()?;
    let kind = String::from_utf8(output.stdout)?;
    if !output.status.success() || matches!(kind.trim(), "tmpfs" | "ramfs") {
        return Err(format!("{} is not on a real disk", dir.display()).into());
    }
    Ok(())
}

async fn until(what: &str, mut done: impl FnMut() -> Result<bool>) -> Result<()> {
    let deadline = Instant::now() + HANG_TIMEOUT;
    while !done()? {
        if Instant::now() > deadline {
            return Err(format!("{what} took too long").into());
        }
        sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

/// A backlog that is due before any worker starts. Event `n` belongs to tenant
/// `n % TENANTS`, as do later arrivals.
async fn fill(store: &Arc<Store>, callers: &[Identity], count: usize) -> Result<Vec<Uuid>> {
    let (store, callers) = (Arc::clone(store), callers.to_vec());
    tokio::task::spawn_blocking(move || {
        (0..count)
            .zip(callers.iter().cycle())
            .map(|(number, caller)| Ok(store.capture(caller, &request(number)?, now)?.event_id))
            .collect()
    })
    .await?
}

struct Drained {
    seconds: f64,
    oldest_age: f64,
    jobs_lost: usize,
}

/// Starts a worker that disappears with jobs in hand, then the real server, and
/// waits until every job of the backlog has ended.
async fn drain(
    store: &Arc<Store>, provider: &Arc<Flaky>, options: Options, arrivals: &mut Arrivals,
    listener: TcpListener, stop: oneshot::Receiver<()>,
) -> Result<(Drained, tokio::task::JoinHandle<Result<()>>)> {
    let filled = now();
    let started = Instant::now();
    let lost = Worker::start(Arc::clone(store), Provider(Arc::clone(provider)), options).await?;
    let counters = lost.counters();
    until("the first worker", || Ok(counters.totals().completed >= 100)).await?;
    drop(lost);
    let jobs_lost = store.queue_stats(now())?.leased;
    if jobs_lost == 0 {
        return Err("the lost worker held no jobs".into());
    }
    let (shared, processor) = (Arc::clone(store), Provider(Arc::clone(provider)));
    let index = Arc::new(TextIndex::open(Arc::clone(store), store.data_dir()));
    let config = Config {
        processor,
        jobs: options,
        limits: Limits::default(),
        models: Models::default(),
        tls: None,
        backups: None,
        access: None,
    };
    let stopped = async { drop(stop.await) };
    let server = tokio::spawn(async move {
        anvay_api::serve(shared, index, config, listener, None, stopped).await?;
        Ok(())
    });
    arrivals.start();
    let mut oldest_age = 0_i64;
    until("the backlog", || {
        let time = now();
        let oldest = store.queue_stats(time)?.oldest;
        oldest_age = oldest.map_or(0, |at| time.as_micros() - at.as_micros()).max(oldest_age);
        Ok(oldest.is_none_or(|at| at > filled))
    })
    .await?;
    let oldest_age = Duration::from_micros(oldest_age.unsigned_abs()).as_secs_f64();
    Ok((Drained { seconds: started.elapsed().as_secs_f64(), oldest_age, jobs_lost }, server))
}

/// What the reopened store holds for every event.
#[derive(Default)]
struct Outcome {
    attempts: usize,
    max_attempts: usize,
    events: usize,
    unfinished: usize,
    wrong: usize,
    /// Microseconds from capture to processed, by event.
    lag: HashMap<Uuid, u64>,
}

/// Requires each acknowledged event, in the order sent, to have the one right
/// result.
fn inspect(dir: &Path, events: &[Uuid]) -> Result<Outcome> {
    let store = Store::open(dir, anvay_storage::Options::default())?;
    let mut outcome = Outcome::default();
    let callers: Vec<Identity> = (0..TENANTS)
        .map(|tenant| Ok(store.authenticate(&token(tenant), now())?))
        .collect::<Result<_>>()?;
    for caller in &callers {
        outcome.events += store.record_counts(caller.tenant())?.events;
    }
    for ((number, event_id), caller) in (0..).zip(events).zip(callers.iter().cycle()) {
        let job = store.job_status(caller, *event_id, now)?.ok_or("a job is missing")?;
        let event = store.event(caller, *event_id, now)?.ok_or("an event is missing")?;
        let attempts = usize::try_from(job.attempts)?;
        outcome.attempts += attempts;
        outcome.max_attempts = outcome.max_attempts.max(attempts);
        if let JobState::Done { at, result } = job.state {
            let right = text(&event.request.content) == text(&request(number)?.content)
                && event.request.fingerprint()? == result;
            outcome.wrong += usize::from(!right);
            let lag = at.as_micros() - event.recorded_at.as_micros();
            outcome.lag.insert(*event_id, u64::try_from(lag).unwrap_or(0));
        } else {
            outcome.unfinished += 1;
        }
    }
    Ok(outcome)
}

async fn measure(work_dir: &Path, workload: Workload, run: usize) -> Result<Measurement> {
    let Workload { seed, backlog, steady, policy } = workload;
    let dir = tempfile::tempdir_in(work_dir)?;
    let store = Arc::new(Store::open(dir.path(), anvay_storage::Options::default())?);
    let callers = provision(&store)?;
    let mut events = fill(&store, &callers, backlog).await?;
    let provider = Arc::new(Flaky { seed: seed + run as u64, calls: Mutex::default() });
    let options = Options { policy, ..Options::default() };
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let (stop, stopped) = oneshot::channel();
    let mut arrivals = Arrivals::new(base, backlog);
    let (drained, server) =
        drain(&store, &provider, options, &mut arrivals, listener, stopped).await?;
    let during = arrivals.sent();
    let sent = arrivals.finish_after(steady).await?;
    until("the last jobs", || Ok(store.queue_stats(now())?.oldest.is_none())).await?;
    let _ = stop.send(());
    server.await??;
    drop(store);
    events.extend(sent.iter().map(|arrival| arrival.event_id));
    let outcome = inspect(dir.path(), &events)?;
    let calls = provider.calls.lock().unwrap_or_else(PoisonError::into_inner).values().sum();
    summarize(run, (backlog, steady, during), &drained, &sent, &outcome, calls)
}

fn summarize(
    run: usize, (backlog, steady, during): (usize, usize, usize), drained: &Drained,
    sent: &[Arrival], outcome: &Outcome, provider_calls: usize,
) -> Result<Measurement> {
    // Only what arrived after the backlog was gone.
    let measured = sent.get(sent.len() - steady..).ok_or("too few arrivals")?;
    let mut latency: Vec<Duration> = measured.iter().map(|arrival| arrival.latency).collect();
    let mut lag: Vec<Duration> = measured
        .iter()
        .filter_map(|arrival| outcome.lag.get(&arrival.event_id))
        .map(|micros| Duration::from_micros(*micros))
        .collect();
    latency.sort_unstable();
    lag.sort_unstable();
    Ok(Measurement {
        run,
        backlog,
        jobs_lost: drained.jobs_lost,
        arrivals_during_drain: during,
        drain_seconds: drained.seconds,
        drain_jobs_per_second: f64::from(u32::try_from(backlog)?) / drained.seconds,
        oldest_job_age_seconds: drained.oldest_age,
        steady_requests: measured.len(),
        capture_p50_ms: percentile(&latency, 50),
        capture_p95_ms: percentile(&latency, 95),
        capture_p99_ms: percentile(&latency, 99),
        lag_p50_ms: percentile(&lag, 50),
        lag_p95_ms: percentile(&lag, 95),
        lag_p99_ms: percentile(&lag, 99),
        attempts: outcome.attempts,
        provider_calls,
        max_attempts_per_event: outcome.max_attempts,
        events: outcome.events,
        unfinished_jobs: outcome.unfinished,
        wrong_results: outcome.wrong + outcome.events.abs_diff(backlog + sent.len()),
    })
}

/// The figures acceptance is judged on. `verify.py` recomputes them.
fn metrics(results: &[Measurement]) -> Value {
    let column = |value: fn(&Measurement) -> f64| {
        let mut values: Vec<f64> = results.iter().map(value).collect();
        values.sort_unstable_by(f64::total_cmp);
        values
    };
    let capture = column(|run| run.capture_p95_ms);
    json!({
        "backlog_runs": results.len(),
        "backlog_jobs": results.iter().map(|run| run.backlog).min(),
        "drain_jobs_per_second": column(|run| run.drain_jobs_per_second).first(),
        "unfinished_jobs": results.iter().map(|run| run.unfinished_jobs).sum::<usize>(),
        "wrong_results": results.iter().map(|run| run.wrong_results).sum::<usize>(),
        "max_attempts_per_event": results.iter().map(|run| run.max_attempts_per_event).max(),
        "steady_capture_p95_ms": capture.get(capture.len().saturating_sub(1) / 2),
        "steady_lag_p95_ms": column(|run| run.lag_p95_ms).last(),
    })
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    require_real_disk(&args.work_dir)?;
    // These match verification/V04/workload.toml when --full is set.
    let (runs, backlog, steady, lease) =
        if args.full { (5, 10_000, 1_000, 30) } else { (1, 1_000, 50, 4) };
    let policy = JobPolicy { lease: Duration::from_secs(lease), ..JobPolicy::default() };
    let workload = Workload { seed: 20_261_223, backlog, steady, policy };
    let mut results = Vec::new();
    let mut outcome = Ok(());
    for run in 0..runs {
        match measure(&args.work_dir, workload, run).await {
            Ok(measurement) => results.push(measurement),
            Err(error) => {
                outcome = Err(error);
                break;
            }
        }
    }
    // Reported even after an error, so that a failure can be recorded as evidence.
    let report = json!({
        "step": "V04",
        "full": args.full,
        "error": outcome.as_ref().err().map(ToString::to_string),
        "metrics": metrics(&results),
        "backlogs": results,
    });
    writeln!(std::io::stdout(), "{}", serde_json::to_string_pretty(&report)?)?;
    outcome
}

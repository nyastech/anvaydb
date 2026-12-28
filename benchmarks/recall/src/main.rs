//! Measures the text index, how soon events become searchable, and recall under
//! load. Prints JSON. See `verification/V05a`, `V05b`, `V03b`, `V06a`,
//! `V07`, `V08a`, `V09a`, `V09b`, `V10a` and `V11`.

mod beliefs;
mod copies;
mod data;
mod erase;
mod facts;
mod frozen;
mod graph;
mod hybrid;
mod index;
mod learned;
mod policies;
mod provider;
mod quality;
mod recall;
mod restore;
mod scale;
mod server;
mod split;
mod transfer;
mod vectors;
mod visibility;

use std::error::Error;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use clap::{Parser, ValueEnum};
use serde::Serialize;
use serde_json::{Value, json};
use tempfile::TempDir;

type Failure = Box<dyn Error + Send + Sync>;
type Result<T> = std::result::Result<T, Failure>;

const SEED: u64 = 20_261_224;

#[derive(Clone, Copy, ValueEnum)]
enum Measure {
    Index,
    Scale,
    Visibility,
    Recall,
    Vectors,
    Copies,
    Hybrid,
    Facts,
    Erase,
    Restore,
    Transfer,
    Beliefs,
    /// Prints the address of a synthetic embedding provider, and serves it until
    /// stopped.
    Provider,
    /// Prints the queries of V09b with what text search finds, one per line.
    /// The committed file must not change once vector search exists.
    Freeze,
    /// Prints the questions of V08a, one per line. The committed file must not change once
    /// recall returns beliefs.
    FreezeSplit,
}

#[derive(Parser)]
struct Args {
    measure: Measure,
    #[arg(long, default_value = "target/release/anvaydb")]
    server: PathBuf,
    /// Folder for the stores under test. It must be on a real disk.
    #[arg(long, default_value = "target/bench")]
    work_dir: PathBuf,
    /// Folder in memory for filling stores, which is not measured. Each event is
    /// synced, so on a disk that alone would take most of the time.
    #[arg(long, default_value = "/dev/shm")]
    fill_dir: PathBuf,
    /// Run the acceptance workload instead of a short development run.
    #[arg(long)]
    full: bool,
}

/// Percentiles in milliseconds.
#[derive(Serialize)]
struct Times {
    p50: f64,
    p95: f64,
    p99: f64,
}

impl Times {
    fn of(times: Vec<Duration>) -> Self {
        let mut times: Vec<f64> = times.into_iter().map(milliseconds).collect();
        times.sort_unstable_by(f64::total_cmp);
        let [p50, p95, p99] = [50, 95, 99].map(|percent| percentile(&times, percent));
        Self { p50, p95, p99 }
    }
}

fn milliseconds(time: Duration) -> f64 {
    time.as_secs_f64() * 1_000.0
}

fn percentile(sorted: &[f64], percent: usize) -> f64 {
    let rank = (sorted.len() * percent).div_ceil(100).max(1) - 1;
    sorted.get(rank).copied().unwrap_or(f64::NAN)
}

fn largest(values: impl Iterator<Item = f64>) -> Option<f64> {
    values.max_by(f64::total_cmp)
}

fn median(values: impl Iterator<Item = f64>) -> Option<f64> {
    let mut values: Vec<f64> = values.collect();
    values.sort_unstable_by(f64::total_cmp);
    values.get(values.len().saturating_sub(1) / 2).copied()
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

/// Copies a folder to a new one in `work_dir`, and waits until it is on the disk,
/// so that writing it does not disturb what is measured next.
fn copy_to_disk(from: &Path, work_dir: &Path) -> Result<TempDir> {
    let dir = tempfile::tempdir_in(work_dir)?;
    let copied = Command::new("cp").arg("-a").arg(from.join(".")).arg(dir.path()).status()?;
    let synced = Command::new("sync").arg("-f").arg(dir.path()).status()?;
    if !copied.success() || !synced.success() {
        return Err("the filled store could not be copied".into());
    }
    Ok(dir)
}

/// Reported even after an error, so that a failure can be recorded as evidence.
fn report(
    args: &Args, name: &str, outcome: &Result<()>, runs: impl Serialize, metrics: &Value,
) -> Result<()> {
    print(args, outcome, metrics, json!({ name: runs }))
}

fn print(args: &Args, outcome: &Result<()>, metrics: &Value, mut report: Value) -> Result<()> {
    let error = outcome.as_ref().err().map(ToString::to_string);
    if let Some(report) = report.as_object_mut() {
        report.insert("full".into(), args.full.into());
        report.insert("error".into(), error.into());
        report.insert("metrics".into(), metrics.clone());
    }
    Ok(writeln!(std::io::stdout(), "{}", serde_json::to_string_pretty(&report)?)?)
}

async fn measure_hybrid(args: &Args) -> Result<()> {
    let (mut runs, mut quality) = (Vec::new(), None);
    let outcome = hybrid::run(args, &mut runs, &mut quality).await;
    let metrics = hybrid::metrics(&runs, quality.as_ref());
    print(args, &outcome, &metrics, json!({ "hybrid": runs, "quality": quality }))?;
    outcome
}

async fn measure_facts(args: &Args) -> Result<()> {
    let mut runs = Vec::new();
    let outcome = facts::run(args, &mut runs).await;
    report(args, "facts", &outcome, &runs, &facts::metrics(&runs))?;
    outcome
}

async fn measure_erasures(args: &Args) -> Result<()> {
    let mut runs = Vec::new();
    let outcome = erase::run(args, &mut runs).await;
    report(args, "erasures", &outcome, &runs, &erase::metrics(&runs))?;
    outcome
}

async fn measure_restores(args: &Args) -> Result<()> {
    let mut runs = Vec::new();
    let outcome = restore::run(args, &mut runs).await;
    report(args, "restores", &outcome, &runs, &restore::metrics(&runs))?;
    outcome
}

async fn measure_transfers(args: &Args) -> Result<()> {
    let mut runs = Vec::new();
    let outcome = transfer::run(args, &mut runs).await;
    report(args, "transfers", &outcome, &runs, &transfer::metrics(&runs))?;
    outcome
}

async fn measure_beliefs(args: &Args) -> Result<()> {
    let (mut runs, mut decided) = (Vec::new(), Vec::new());
    let outcome = beliefs::run(args, &mut runs, &mut decided).await;
    let metrics = beliefs::metrics(&runs, &decided);
    let changes = learned::changes(&decided);
    let report = json!({ "beliefs": runs, "decided": decided, "changes": changes });
    print(args, &outcome, &metrics, report)?;
    outcome
}

fn measure_index(args: &Args) -> Result<()> {
    let mut runs = Vec::new();
    let outcome = index::run(&args.fill_dir, &args.work_dir, args.full, &mut runs);
    report(args, "index", &outcome, &runs, &index::metrics(&runs))?;
    outcome
}

async fn measure_scale(args: &Args) -> Result<()> {
    let mut found = scale::Report::default();
    let outcome = scale::run(args, &mut found).await;
    print(args, &outcome, &scale::metrics(&found), serde_json::to_value(&found)?)?;
    outcome
}

async fn measure_copies(args: &Args) -> Result<()> {
    let mut found = copies::Report::default();
    let outcome = copies::run(args, &mut found).await;
    print(args, &outcome, &copies::metrics(&found), serde_json::to_value(&found)?)?;
    outcome
}

async fn serve_provider() -> Result<()> {
    let url = provider::start(hybrid::PROVIDER_DELAY).await?;
    writeln!(std::io::stdout(), "{url}")?;
    std::future::pending().await
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    require_real_disk(&args.work_dir)?;
    match args.measure {
        Measure::Index => measure_index(&args),
        Measure::Visibility => {
            let mut runs = Vec::new();
            let outcome = visibility::run(&args.server, &args.work_dir, args.full, &mut runs).await;
            report(&args, "visibility", &outcome, &runs, &visibility::metrics(&runs))?;
            outcome
        }
        Measure::Vectors => {
            let mut runs = Vec::new();
            let outcome = vectors::run(&args, &mut runs).await;
            report(&args, "vectors", &outcome, &runs, &vectors::metrics(&runs))?;
            outcome
        }
        Measure::Copies => measure_copies(&args).await,
        Measure::Scale => measure_scale(&args).await,
        Measure::Facts => measure_facts(&args).await,
        Measure::Erase => measure_erasures(&args).await,
        Measure::Restore => measure_restores(&args).await,
        Measure::Transfer => measure_transfers(&args).await,
        Measure::Beliefs => measure_beliefs(&args).await,
        Measure::Hybrid => measure_hybrid(&args).await,
        Measure::Provider => serve_provider().await,
        Measure::Freeze => {
            let dir = tempfile::tempdir_in(&args.fill_dir)?;
            frozen::write(&frozen::build(dir.path())?, std::io::stdout().lock())
        }
        Measure::FreezeSplit => split::write(std::io::stdout().lock()),
        Measure::Recall => {
            let mut runs = Vec::new();
            let outcome = recall::run(&args, &mut runs).await;
            report(&args, "recall", &outcome, &runs, &recall::metrics(&runs))?;
            outcome
        }
    }
}

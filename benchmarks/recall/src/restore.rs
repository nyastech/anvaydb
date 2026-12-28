//! V11: losing a store and restoring it, up to a search that finds everything.

use std::error::Error;
use std::ops::Range;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{JoinHandle, sleep};
use std::time::{Duration, Instant};
use std::{fs, io};

use anvay_core::{ScopePath, Timestamp};
use anvay_storage::{Options, Question, Store};
use serde::Serialize;
use serde_json::{Value, json};

use crate::data::{self, TENANTS};
use crate::erase::{Event, Events, PER_FACT, fill, look, name, times};
use crate::server::{HANG_TIMEOUT, Server};
use crate::{Args, Result, copy_to_disk, largest};

const BLOCK: u64 = 4_096;
/// How often the size of the new store is looked at.
pub const LOOK: Duration = Duration::from_millis(100);
/// Of those that are left, one in so many is looked for in every way there is.
/// Not a multiple of [`PER_FACT`], so that those with and without a fact are among them.
const LOOKED_FOR: usize = 499;

struct Workload {
    runs: usize,
    events: usize,
    erased: usize,
}

const FULL: Workload = Workload { runs: 5, events: 100_000, erased: 1_000 };
const SHORT: Workload = Workload { runs: 1, events: 4_000, erased: 40 };

#[derive(Serialize)]
pub struct Measurement {
    run: usize,
    events: usize,
    facts: usize,
    scopes: usize,
    erased: usize,
    /// The hours between two checkpoints, unless the server is told otherwise.
    interval_h: f64,
    /// Making the checkpoint, with opening the store.
    backup_s: f64,
    checkpoint_bytes: u64,
    /// `anvaydb restore`, from its start to its end.
    restore_s: f64,
    /// From the start of that until the new server finds everything.
    recovery_s: f64,
    /// The most that the folder of the new store took until then.
    disk: Space,
    /// Events, receipts, jobs and changes of all tenants, in the lost store and the new one.
    lost: [usize; 4],
    restored: [usize; 4],
    looked_for: usize,
    /// Events and facts that are not the same in both stores.
    different: usize,
    /// Of the events that are left, those that something did not find, or found without need.
    wrong: usize,
    /// How often something erased was found.
    returned: usize,
}

/// The three places, as folders beside each other.
struct Places(tempfile::TempDir);

impl Places {
    fn new(work_dir: &Path) -> Result<Self> {
        let places = Self(tempfile::tempdir_in(work_dir)?);
        for name in ["checkpoints", "ledger", "mark"] {
            fs::create_dir(places.at(name))?;
        }
        Ok(places)
    }

    fn at(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn options(&self) -> Result<Vec<String>> {
        let mut options = Vec::new();
        for (option, name) in [("backup", "checkpoints"), ("ledger", "ledger"), ("mark", "mark")] {
            let folder = fs::canonicalize(self.at(name))?;
            options.extend([format!("--{option}-url"), format!("file://{}", folder.display())]);
        }
        Ok(options)
    }
}

/// What a folder takes on the disk, in bytes.
#[derive(Clone, Copy, Default, Serialize)]
pub struct Space {
    all: u64,
    /// What is in the files.
    pub written: u64,
    /// What `RocksDB` keeps free for its log, whatever the size of the store.
    reserved: u64,
}

fn unless_gone<T>(found: io::Result<T>) -> io::Result<Option<T>> {
    match found {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        found => found.map(Some),
    }
}

impl Space {
    /// Files can go while this looks.
    pub fn of(folder: &Path) -> io::Result<Self> {
        let mut sum = Self::default();
        let Some(entries) = unless_gone(fs::read_dir(folder))? else { return Ok(sum) };
        for entry in entries {
            let entry = entry?;
            let Some(found) = unless_gone(entry.metadata())? else { continue };
            let space = if found.is_dir() {
                Self::of(&entry.path())?
            } else {
                let all = found.blocks() * 512;
                let written = all.min(found.len().next_multiple_of(BLOCK));
                Self { all, written, reserved: all - written }
            };
            sum = sum.with(space, |sum, more| sum + more);
        }
        Ok(sum)
    }

    fn with(self, other: Self, merge: impl Fn(u64, u64) -> u64) -> Self {
        Self {
            all: merge(self.all, other.all),
            written: merge(self.written, other.written),
            reserved: merge(self.reserved, other.reserved),
        }
    }
}

/// Looks at the size of a folder until it is told to stop.
struct Watched {
    stop: Arc<AtomicBool>,
    most: JoinHandle<io::Result<Space>>,
}

impl Watched {
    fn new(folder: PathBuf) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let most = std::thread::spawn(move || {
            let mut most = Space::default();
            while !stopped.load(Ordering::Relaxed) {
                most = most.with(Space::of(&folder)?, u64::max);
                sleep(LOOK);
            }
            Ok(most.with(Space::of(&folder)?, u64::max))
        });
        Self { stop, most }
    }

    fn end(self) -> Result<Space> {
        self.stop.store(true, Ordering::Relaxed);
        Ok(self.most.join().map_err(|_| "the size could not be watched")??)
    }
}

/// Runs a command of the server to its end, and returns how long it took. One that hangs is
/// stopped, long after what the gate allows.
pub fn timed(program: &Path, name: &str, data: &Path, options: &[String]) -> Result<f64> {
    tokio::task::block_in_place(|| run_to_end(program, name, data, options))
}

fn run_to_end(program: &Path, name: &str, data: &Path, options: &[String]) -> Result<f64> {
    let start = Instant::now();
    let mut command = Command::new(program);
    command.args([name, "--data-dir"]).arg(data).args(options).stdout(std::process::Stdio::null());
    let mut child: Child = command.spawn()?;
    let ended = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if start.elapsed() > 16 * HANG_TIMEOUT {
            child.kill()?;
            break child.wait()?;
        }
        sleep(Duration::from_millis(2));
    };
    if !ended.success() {
        return Err(format!("anvaydb {name} failed").into());
    }
    Ok(start.elapsed().as_secs_f64())
}

/// The hours between two checkpoints, as the server itself tells its default.
fn interval_h(program: &Path) -> Result<f64> {
    let help = Command::new(program).args(["serve", "--help"]).output()?.stdout;
    let help = String::from_utf8(help)?;
    let (_, option) = help.split_once("--backup-interval").ok_or("no interval")?;
    let (_, value) = option.split_once("[default: ").ok_or("no default interval")?;
    let (seconds, _) = value.split_once(']').ok_or("no default interval")?;
    Ok(seconds.parse::<f64>()? / 3_600.0)
}

/// What these tenants have, as counted in the store itself.
pub fn counts(store: &Store, tenants: Range<usize>) -> Result<[usize; 4]> {
    let mut all = [0; 4];
    for tenant in tenants {
        let caller = store.authenticate(&data::token(tenant), Timestamp::from_micros(0))?;
        let found = store.record_counts(caller.tenant())?;
        let found = [found.events, found.receipts, found.jobs, found.changes];
        all.iter_mut().zip(found).for_each(|(sum, count)| *sum += count);
    }
    Ok(all)
}

pub fn open(data: &Path) -> Result<Store> {
    Ok(Store::open(data, Options::default())?)
}

/// The workspaces of these tenants, with their events.
fn of_tenants<'a>(
    events: &'a Events, tenants: &Range<usize>,
) -> impl Iterator<Item = (usize, &'a Vec<Event>)> {
    let tenants = tenants.clone();
    events.iter().enumerate().filter(move |(place, _)| tenants.contains(&data::tenant(*place)))
}

/// Compares every event of these tenants, and the answer about every fact.
pub fn different(
    lost: &Store, restored: &Store, events: &Events, tenants: &Range<usize>,
) -> Result<usize> {
    let now = || Timestamp::from_micros(1);
    let mut different = 0;
    for (workspace, of_workspace) in of_tenants(events, tenants) {
        let token = data::token(data::tenant(workspace));
        let scope = ScopePath::parse(&data::scope(workspace))?;
        let stores = [lost, restored];
        let callers = [lost.authenticate(&token, now())?, restored.authenticate(&token, now())?];
        for event in of_workspace {
            let question = Question {
                subject: name(event.number),
                predicate: None,
                qualifiers: [].into(),
                valid_at: Some(now()),
                known_at: None,
                limit: 10,
            };
            let mut found = Vec::new();
            for (store, caller) in stores.iter().zip(&callers) {
                let kept = store.event(caller, event.id, now)?;
                let answer = event.number.is_multiple_of(PER_FACT);
                let answer =
                    answer.then(|| store.ask(caller, &scope, &question, now)).transpose()?;
                found.push(format!("{kept:?} {answer:?}"));
            }
            different += usize::from(found.first() != found.last());
        }
    }
    Ok(different)
}

/// Some events of each workspace, as evenly as there are any.
pub fn choose(events: &Events, count: usize) -> Vec<(usize, &[Event])> {
    let mut left = count;
    let mut chosen = Vec::new();
    for (place, of_workspace) in events.iter().enumerate() {
        let share = left.div_ceil(events.len() - place).min(of_workspace.len() / 2);
        chosen.push((place, of_workspace.get(..share).unwrap_or_default()));
        left -= share;
    }
    chosen.retain(|(_, events)| !events.is_empty());
    chosen
}

/// Erases them, and waits until each erasure is complete, and so stored outside too.
pub async fn erase(server: &Server, chosen: &[(usize, &[Event])]) -> Result<()> {
    let mut waiting = Vec::new();
    for (workspace, events) in chosen {
        let ids: Vec<_> = events.iter().map(|event| event.id).collect();
        let body = json!({ "scope": data::scope(*workspace), "event_ids": ids });
        let reply = server.post(*workspace, "/v1/events/erase", &body).await?;
        let reply: Value = reply.error_for_status()?.json().await?;
        let id = reply.pointer("/erasures/0").and_then(Value::as_str).ok_or("no erasure")?;
        waiting.push((*workspace, format!("/v1/erasures/{id}")));
    }
    let end = Instant::now() + 10 * HANG_TIMEOUT;
    // The files are written again for several at once, so they end together.
    while let Some((workspace, path)) = waiting.last() {
        let state: Value = server.get(*workspace, path).await?.json().await?;
        if state.get("status").and_then(Value::as_str) == Some("complete") {
            waiting.pop();
        } else if Instant::now() > end {
            return Err("an erasure never completed".into());
        } else {
            tokio::time::sleep(LOOK).await;
        }
    }
    Ok(())
}

/// How many of those that are left were not found as they should be.
pub async fn wrong(
    server: &Server, events: &Events, erased: &[(usize, &[Event])], tenants: &Range<usize>,
) -> Result<(usize, usize)> {
    let (mut wrong, mut looked_for) = (0, 0);
    for (workspace, of_workspace) in of_tenants(events, tenants) {
        let gone = erased.iter().find(|(place, _)| *place == workspace);
        let left = of_workspace.get(gone.map_or(0, |(_, gone)| gone.len())..).unwrap_or_default();
        for event in left.iter().filter(|event| event.number.is_multiple_of(LOOKED_FOR)) {
            // One without a fact must also not be found with one.
            let has_fact = event.number.is_multiple_of(PER_FACT);
            let expected = [true, has_fact, true, has_fact];
            looked_for += 1;
            wrong += usize::from(look(server, workspace, event).await? != Some(expected));
        }
    }
    Ok((wrong, looked_for))
}

pub async fn returned(server: &Server, erased: &[(usize, &[Event])]) -> Result<usize> {
    let mut returned = 0;
    for (workspace, events) in erased {
        for event in *events {
            returned += times(look(server, *workspace, event).await?.ok_or("a request failed")?);
        }
    }
    Ok(returned)
}

struct Recovery {
    restore_s: f64,
    all_s: f64,
    disk: Space,
}

/// Restores to a new folder, and starts a server on it that finds everything.
async fn recover(args: &Args, data: &Path, options: &[String]) -> Result<(Server, Recovery)> {
    let watched = Watched::new(data.to_owned());
    let recovered = async {
        let start = Instant::now();
        let restore_s = timed(&args.server, "restore", data, options)?;
        let server = Server::start_with_options(&args.server, data, options)?;
        server.wait_searchable().await?;
        Ok::<_, Box<dyn Error + Send + Sync>>((server, restore_s, start.elapsed().as_secs_f64()))
    };
    let recovered = recovered.await;
    // Also after a failure, or it would go on.
    let disk = watched.end();
    let (server, restore_s, all_s) = recovered?;
    Ok((server, Recovery { restore_s, all_s, disk: disk? }))
}

async fn measure(
    args: &Args, filled: &Path, run: usize, workload: &Workload, events: &Events,
) -> Result<Measurement> {
    let all = 0..TENANTS;
    let lost = copy_to_disk(filled, &args.work_dir)?;
    let places = Places::new(&args.work_dir)?;
    let options = places.options()?;
    let backup_s = timed(&args.server, "backup", lost.path(), &options)?;
    let checkpoint_bytes = Space::of(&places.at("checkpoints"))?.all;
    let chosen = choose(events, workload.erased);
    let server = Server::start_with_options(&args.server, lost.path(), &options)?;
    server.wait_searchable().await?;
    erase(&server, &chosen).await?;
    // Killed, as if the machine was gone. The files stay only to be compared with.
    drop(server);
    let new = tempfile::tempdir_in(&args.work_dir)?;
    let data = new.path().join("data");
    let (server, recovery) = recover(args, &data, &options).await?;
    let (wrong, looked_for) = wrong(&server, events, &chosen, &all).await?;
    let returned = returned(&server, &chosen).await?;
    drop(server);
    let (lost_store, new_store) = (open(lost.path())?, open(&data)?);
    Ok(Measurement {
        run,
        events: workload.events,
        facts: workload.events.div_ceil(PER_FACT),
        scopes: data::WORKSPACES,
        erased: chosen.iter().map(|(_, events)| events.len()).sum(),
        interval_h: interval_h(&args.server)?,
        backup_s,
        checkpoint_bytes,
        restore_s: recovery.restore_s,
        recovery_s: recovery.all_s,
        disk: recovery.disk,
        lost: counts(&lost_store, all.clone())?,
        restored: counts(&new_store, all.clone())?,
        different: different(&lost_store, &new_store, events, &all)?,
        looked_for,
        wrong,
        returned,
    })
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

#[allow(clippy::cast_precision_loss)]
pub fn metrics(results: &[Measurement]) -> Value {
    let ratio = |run: &Measurement| run.disk.written as f64 / run.checkpoint_bytes as f64;
    let differ = |run: &Measurement| {
        let pairs = run.lost.iter().zip(run.restored);
        pairs.map(|(lost, restored)| lost.abs_diff(restored)).sum::<usize>()
            + run.different
            + run.wrong
    };
    // The oldest that the newest one can be: until the next is due, and has been made.
    let age = |run: &Measurement| run.interval_h + run.backup_s / 3_600.0;
    let reserved = |run: &Measurement| run.disk.reserved as f64 / 1_048_576.0;
    json!({
        "restore_runs": results.len(),
        "recovery_max_s": largest(results.iter().map(|run| run.recovery_s)),
        "checkpoint_age_max_h": largest(results.iter().map(age)),
        "peak_disk_ratio_max": largest(results.iter().map(ratio)),
        "reserved_disk_max_mib": largest(results.iter().map(reserved)),
        "record_mismatches": results.iter().map(differ).sum::<usize>(),
        "erased_returned": results.iter().map(|run| run.returned).sum::<usize>(),
    })
}

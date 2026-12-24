//! V03b: how long a captured event takes to become searchable.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};
use tokio::time::{Instant, sleep};

use crate::data::{self, Random, WORKSPACES};
use crate::server::{HANG_TIMEOUT, Server, paced};
use crate::{Result, SEED, Times, largest, median};

const WRITES_PER_SECOND: u32 = 5;
const POLL: Duration = Duration::from_millis(20);

#[derive(Serialize)]
pub struct Measurement {
    run: usize,
    events: usize,
    capture: Times,
    /// From when the capture was due to a recall that returns the event.
    visible: Times,
    never_visible: usize,
    /// Events that a recall returned more than once.
    duplicates: usize,
    peak_rss_kib: u64,
}

struct Followed {
    workspace: usize,
    word: String,
    id: String,
    capture: Duration,
    visible: Option<Duration>,
}

fn times_found(events: &[Value], id: &str) -> usize {
    events.iter().filter(|event| event.get("id").and_then(Value::as_str) == Some(id)).count()
}

async fn follow(server: &Server, seed: u64, index: usize, due: Instant) -> Result<Followed> {
    let mut random = Random::new(seed ^ (index as u64) << 20);
    let workspace = random.skewed(WORKSPACES);
    let word = format!("unique{index}");
    let text = format!("{word} {}", data::words(&mut random, 20));
    let id = server.capture(workspace, &json!({ "kind": "text", "text": text })).await?;
    let (capture, id) = (due.elapsed(), id.to_string());
    let mut visible = None;
    while visible.is_none() && due.elapsed() < HANG_TIMEOUT {
        let found = server.recall(workspace, &word).await?;
        if found.is_some_and(|events| times_found(&events, &id) > 0) {
            visible = Some(due.elapsed());
        } else {
            sleep(POLL).await;
        }
    }
    Ok(Followed { workspace, word, id, capture, visible })
}

async fn measure(
    program: &Path, work_dir: &Path, run: usize, events: usize,
) -> Result<Measurement> {
    let dir = tempfile::tempdir_in(work_dir)?;
    drop(data::store(dir.path())?);
    let server = Arc::new(Server::start(program, dir.path())?);
    server.wait_searchable().await?;
    let (shared, seed) = (Arc::clone(&server), SEED + run as u64);
    let followed = paced(events, WRITES_PER_SECOND, move |index, due| {
        let server = Arc::clone(&shared);
        async move { follow(&server, seed, index, due).await }
    })
    .await?;
    let [mut never_visible, mut duplicates] = [0; 2];
    for event in &followed {
        // Again at the end, once every later change was applied too.
        let found = server.recall(event.workspace, &event.word).await?.unwrap_or_default();
        match times_found(&found, &event.id) {
            0 => never_visible += 1,
            1 if event.visible.is_none() => never_visible += 1,
            1 if found.len() == 1 => {}
            _ => duplicates += 1,
        }
    }
    Ok(Measurement {
        run,
        events: followed.len(),
        capture: Times::of(followed.iter().map(|event| event.capture).collect()),
        visible: Times::of(followed.iter().filter_map(|event| event.visible).collect()),
        never_visible,
        duplicates,
        peak_rss_kib: server.peak_rss_kib()?,
    })
}

pub async fn run(
    program: &Path, work_dir: &Path, full: bool, results: &mut Vec<Measurement>,
) -> Result<()> {
    let (runs, events) = if full { (5, 1_000) } else { (1, 25) };
    for run in 0..runs {
        results.push(measure(program, work_dir, run, events).await?);
    }
    Ok(())
}

pub fn metrics(results: &[Measurement]) -> Value {
    json!({
        "visibility_runs": results.len(),
        "visibility_events": results.iter().map(|run| run.events).sum::<usize>(),
        "visible_p95_ms": largest(results.iter().map(|run| run.visible.p95)),
        "never_visible": results.iter().map(|run| run.never_visible).sum::<usize>(),
        "duplicate_results": results.iter().map(|run| run.duplicates).sum::<usize>(),
        "capture_p95_ms": median(results.iter().map(|run| run.capture.p95)),
    })
}

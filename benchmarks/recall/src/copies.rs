//! V06b: exact search with copies in memory, without them, and an HNSW graph, by the number of
//! vectors in a scope.

use std::path::Path;
use std::time::Duration;

use anvay_core::{ScopePath, Timestamp};
use anvay_storage::{Copies, Near, Options, Store, UnitVector, VectorSet};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::data::{self, Random};
use crate::provider::{self, DIMENSION, Embedder, add, direction};
use crate::vectors::{Event, LIMIT, is_exact, login, peak_memory, store_all};
use crate::{Args, Result, SEED, Times, copy_to_disk, graph, largest};

/// What the server uses if it is not told otherwise.
const COPIES: Copies =
    Copies { bytes: 256 * 1024 * 1024, smallest: 1_000, keep: Duration::from_secs(60) };
/// The independent search takes long, so it checks one query in so many.
const CHECKED: usize = 10;
/// How much of one direction all texts have in common. Many models give any two texts a high
/// similarity, which makes the nearest ones harder to tell apart.
const SHAPES: [(&str, f32); 2] = [("apart", 0.0), ("close", 1.8)];

struct Size {
    runs: usize,
    scopes: &'static [usize],
    queries: usize,
}

const FULL: Size =
    Size { runs: 2, scopes: &[100_000, 30_000, 10_000, 3_000, 1_000, 300], queries: 300 };
const SHORT: Size = Size { runs: 1, scopes: &[3_000, 1_000, 300], queries: 50 };

#[derive(Serialize)]
struct Group {
    vectors: usize,
    queries: usize,
    /// Queries whose results differ from those without a copy, in any bit.
    mismatches: usize,
    /// Queries that were also checked by an independent search, and differ from it.
    checked: usize,
    wrong: usize,
    without: Times,
    with: Times,
    /// The search that also makes the copy.
    first_ms: f64,
    /// Searches with a copy that still compared with all vectors.
    declined: u64,
    /// Searches that read only some of the vectors.
    answered: u64,
}

#[derive(Serialize)]
pub struct Measurement {
    run: usize,
    shape: &'static str,
    groups: Vec<Group>,
    copied_bytes: usize,
    /// Of a server that has all copies and answers recalls of the largest scope.
    peak_rss_kib: u64,
}

#[derive(Default, Serialize)]
pub struct Report {
    copies: Vec<Measurement>,
    graphs: Vec<graph::Measured>,
}

/// Moves a vector towards one that all have in common, and gives it length 1.
fn shift(mut vector: Vec<f32>, common: &[f32], by: f32) -> Result<Vec<f32>> {
    let length = |vector: &[f32]| vector.iter().map(|number| number * number).sum::<f32>().sqrt();
    let by = by * length(&vector) / length(common);
    add(&mut vector, common, by);
    let length = length(&vector);
    if length == 0.0 {
        return Err("a text has no direction".into());
    }
    for number in &mut vector {
        *number /= length;
    }
    Ok(vector)
}

fn fill(dir: &Path, scopes: &[usize], embedder: &Embedder) -> Result<Vec<Event>> {
    let (store, callers) = data::store(dir)?;
    let mut random = Random::new(SEED);
    let mut made = Vec::with_capacity(scopes.iter().sum());
    for (workspace, count) in scopes.iter().enumerate() {
        for _ in 0..*count {
            let content = data::content(&mut random, workspace);
            let vector = embedder.embed(&content.readable());
            let request = data::request(content, workspace, i64::try_from(made.len())?)?;
            let caller = data::caller(&callers, workspace)?;
            let id = store.capture(caller, &request, || Timestamp::from_micros(0))?.event_id;
            made.push((workspace, id, vector));
        }
    }
    Ok(made)
}

/// The results and times of every query in one scope, and the time of a first search.
struct Searched {
    found: Vec<Vec<Near>>,
    times: Vec<Duration>,
    first: Duration,
    declined: u64,
    answered: u64,
}

fn search(
    store: &Store, set: &VectorSet, workspace: usize, queries: &[Vec<f32>],
) -> Result<Searched> {
    let tenant = login(store, data::tenant(workspace))?.tenant();
    let scope = ScopePath::parse(&data::scope(workspace))?;
    let ask = |query: &Vec<f32>| -> Result<(Vec<Near>, Duration)> {
        let query = UnitVector::new(query.clone()).ok_or("a query has no direction")?;
        let started = Instant::now();
        let nearest = store.nearest(set, tenant, &scope, &query, LIMIT, 0.0)?;
        Ok((nearest.found, started.elapsed()))
    };
    let (_, first) = ask(queries.first().ok_or("no query")?)?;
    let before = store.copied_vectors();
    let (mut found, mut times) = (Vec::new(), Vec::new());
    for query in queries {
        let (near, time) = ask(query)?;
        found.push(near);
        times.push(time);
    }
    let after = store.copied_vectors();
    let declined = after.declined - before.declined;
    let answered = after.searches - before.searches;
    Ok(Searched { found, times, first, declined, answered })
}

fn compare(
    events: &[Event], workspace: usize, queries: &[Vec<f32>], without: Searched, with: Searched,
) -> Group {
    let own: Vec<_> = events.iter().filter(|event| event.0 == workspace).collect();
    let pairs = without.found.iter().zip(&with.found);
    let checked = || queries.iter().zip(&with.found).step_by(CHECKED);
    let is_wrong = |(query, found): &(&Vec<f32>, &Vec<Near>)| {
        let ids: Vec<_> = found.iter().map(|near| near.event_id).collect();
        !is_exact(&own, query, &ids)
    };
    Group {
        vectors: own.len(),
        queries: queries.len(),
        mismatches: pairs.filter(|(without, with)| without != with).count(),
        checked: checked().count(),
        wrong: checked().filter(is_wrong).count(),
        first_ms: crate::milliseconds(with.first),
        declined: with.declined,
        answered: with.answered,
        without: Times::of(without.times),
        with: Times::of(with.times),
    }
}

async fn measure(
    args: &Args, size: &Size, filled: &Path, shape: &'static str, events: &[Event],
    queries: &[Vec<f32>],
) -> Result<Measurement> {
    let dir = copy_to_disk(filled, &args.work_dir)?;
    let open =
        |copies| Store::open(dir.path(), Options { vectors: true, copies, ..Options::default() });
    let store = open(None)?;
    let set = store_all(&store, &provider::space(), events)?;
    let each = |store: &Store| -> Result<Vec<Searched>> {
        (0..size.scopes.len()).map(|workspace| search(store, &set, workspace, queries)).collect()
    };
    drop(store);
    // Opened again for both, or this one would find what was just written still in memory.
    let without = each(&open(None)?)?;
    let store = open(Some(COPIES))?;
    let with = each(&store)?;
    let copied_bytes = store.copied_vectors().bytes;
    drop(store);
    let pairs = without.into_iter().zip(with).enumerate();
    let groups = pairs
        .map(|(workspace, (without, with))| compare(events, workspace, queries, without, with))
        .collect();
    // Each of these recalls makes the copy of its scope.
    let all: Vec<_> = (0..size.scopes.len()).collect();
    let peak_rss_kib = peak_memory(args, dir.path(), &all, queries.len()).await?;
    Ok(Measurement { run: 0, shape, groups, copied_bytes, peak_rss_kib })
}

/// One graph for each scope, built all at once, since that takes minutes. Then each is
/// searched on its own, as the copies are.
fn graphs(
    size: &Size, shape: &'static str, events: &[Event], queries: &[Vec<f32>],
) -> Result<Vec<graph::Measured>> {
    let own = |workspace| {
        let own = events.iter().filter(move |event| event.0 == workspace);
        own.map(|(_, _, vector)| vector.as_slice()).collect::<Vec<_>>()
    };
    // Collected first, or each would only start once the one before has ended.
    #[allow(clippy::needless_collect)]
    std::thread::scope(|threads| {
        let started: Vec<_> = (0..size.scopes.len())
            .map(|workspace| threads.spawn(move || graph::Built::new(own(workspace))))
            .collect();
        let ended = started.into_iter().map(|thread| thread.join().map_err(|_| "a graph failed"));
        let built = ended.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(built.iter().map(|graph| graph.measure(shape, queries)).collect())
    })
}

pub async fn run(args: &Args, report: &mut Report) -> Result<()> {
    let size = if args.full { &FULL } else { &SHORT };
    let embedder = Embedder::default();
    let filled = tempfile::tempdir_in(&args.fill_dir)?;
    let mut events = fill(filled.path(), size.scopes, &embedder)?;
    let mut random = Random::new(SEED + 700);
    let texts = (0..size.queries).map(|_| {
        let words = 1 + random.below(8);
        embedder.embed(&data::words(&mut random, words))
    });
    let texts: Vec<_> = texts.collect();
    let common = direction("what all texts have in common", DIMENSION);
    for (shape, by) in SHAPES {
        // The first shape changes only the lengths, so the second can start from it.
        for (_, _, vector) in &mut events {
            *vector = shift(std::mem::take(vector), &common, by)?;
        }
        let queries = texts.iter().map(|query| shift(query.clone(), &common, by));
        let queries = queries.collect::<Result<Vec<_>>>()?;
        for run in 0..size.runs {
            let measured = measure(args, size, filled.path(), shape, &events, &queries).await?;
            report.copies.push(Measurement { run, ..measured });
        }
        report.graphs.extend(graphs(size, shape, &events, &queries)?);
    }
    Ok(())
}

#[allow(clippy::cast_precision_loss)]
pub fn metrics(report: &Report) -> Value {
    let groups = || report.copies.iter().flat_map(|run| &run.groups);
    let copied = || groups().filter(|group| group.vectors >= COPIES.smallest);
    let most = groups().map(|group| group.vectors).max();
    let slowest = groups().filter(|group| Some(group.vectors) == most).map(|group| group.with.p95);
    let asked: usize = copied().map(|group| group.queries).sum();
    let declined: u64 = copied().map(|group| group.declined).sum();
    let memory = report.copies.iter().map(|run| run.peak_rss_kib as f64 / 1_024.0);
    json!({
        "copy_runs": report.copies.len(),
        "copy_largest_scope": most,
        "copy_mismatches": groups().map(|group| group.mismatches + group.wrong).sum::<usize>(),
        "copy_query_p95_ms": largest(slowest),
        "copy_slower_groups": copied().filter(|group| group.with.p95 >= group.without.p95).count(),
        "copy_first_search_ms": largest(copied().map(|group| group.first_ms)),
        "copy_declined_share": declined as f64 / asked.max(1) as f64,
        "copy_peak_rss_mib": largest(memory),
    })
}

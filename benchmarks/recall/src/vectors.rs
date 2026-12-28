//! V06a: exact search over vectors, compared with an independent search.

use std::cmp::Reverse;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anvay_core::ScopePath;
use anvay_storage::{
    Embedded, Identity, Options, Store, UnitVector, VectorSet, VectorSpace, VectorUpdate,
};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::time::Instant;
use uuid::Uuid;

use crate::data::{self, Random, WORKSPACES};
use crate::provider::{self, DIMENSION, Embedder};
use crate::server::{Server, paced};
use crate::{Args, Result, SEED, Times, copy_to_disk, largest, median};

/// What a recall with the default limit asks for.
pub const LIMIT: usize = 30;
/// As many as one step of the server stores.
const BATCH: usize = 64;
/// The reference uses 64-bit numbers, so it rounds differently.
const EQUAL: f64 = 1e-6;

#[derive(Serialize)]
struct Group {
    name: &'static str,
    vectors: usize,
    queries: usize,
    /// Queries whose results differ from those of the reference.
    mismatches: usize,
    search: Times,
}

#[derive(Serialize)]
pub struct Measurement {
    run: usize,
    events: usize,
    dimension: usize,
    store_seconds: f64,
    bytes_per_event: u64,
    groups: Vec<Group>,
    /// Of a server that answers recalls of the largest workspaces.
    peak_rss_kib: u64,
}

/// The workspace, ID and vector of an event.
pub type Event = (usize, Uuid, Vec<f32>);

/// Captures the events, and makes their vectors but does not store them.
pub fn fill(dir: &Path, events: usize, embedder: &Embedder) -> Result<Vec<Event>> {
    let (store, callers) = data::store(dir)?;
    let mut random = Random::new(SEED);
    let mut made = Vec::with_capacity(events);
    for n in 0..events {
        let workspace = random.skewed(WORKSPACES);
        let content = data::content(&mut random, workspace);
        let vector = embedder.embed(&content.readable());
        let request = data::request(content, workspace, i64::try_from(n)?)?;
        let caller = data::caller(&callers, workspace)?;
        let now = anvay_core::Timestamp::from_micros(0);
        made.push((workspace, store.capture(caller, &request, || now)?.event_id, vector));
    }
    Ok(made)
}

/// Stores the vectors as the server would, and returns the set.
pub fn store_all(store: &Store, space: &VectorSpace, events: &[Event]) -> Result<VectorSet> {
    let set = store.vector_set(space)?;
    for tenant in 0..data::TENANTS {
        let identity = login(store, tenant)?;
        let own: Vec<_> = events.iter().filter(|event| data::tenant(event.0) == tenant).collect();
        let mut position = 0;
        for batch in own.chunks(BATCH) {
            let update = |(_, id, vector): &&Event| -> Result<VectorUpdate> {
                position += 1;
                let vector = UnitVector::new(vector.clone()).ok_or("a vector has no direction")?;
                let embedded = Some((position, Embedded::Vector(vector)));
                Ok(VectorUpdate { event_id: *id, embedded })
            };
            let updates = batch.iter().map(update).collect::<Result<Vec<_>>>()?;
            store.store_vectors(&set, identity.tenant(), position, &updates)?;
        }
    }
    Ok(set)
}

pub fn login(store: &Store, tenant: usize) -> Result<Identity> {
    Ok(store.authenticate(&data::token(tenant), anvay_core::Timestamp::from_micros(0))?)
}

fn cosine(left: &[f32], right: &[f32]) -> f64 {
    let product = |a: &[f32], b: &[f32]| -> f64 {
        a.iter().zip(b).map(|(a, b)| f64::from(*a) * f64::from(*b)).sum()
    };
    product(left, right) / (product(left, left) * product(right, right)).sqrt()
}

/// Whether `found` is what comparing with every vector gives.
pub fn is_exact(own: &[&Event], query: &[f32], found: &[Uuid]) -> bool {
    let mut all: Vec<(f64, Uuid)> =
        own.iter().map(|(_, id, vector)| (cosine(query, vector), *id)).collect();
    all.retain(|(cosine, _)| *cosine > 0.0);
    all.sort_unstable_by(|a, b| b.0.total_cmp(&a.0).then(b.1.cmp(&a.1)));
    let similar = |id: &Uuid| all.iter().find(|(_, other)| other == id).map(|(cosine, _)| *cosine);
    let mut different = found.to_vec();
    different.sort_unstable();
    different.dedup();
    found.len() == all.len().min(LIMIT)
        && different.len() == found.len()
        && found.iter().zip(&all).all(|(id, (cosine, expected))| {
            id == expected || similar(id).is_some_and(|other| (other - cosine).abs() <= EQUAL)
        })
}

fn search(
    store: &Store, set: &VectorSet, events: &[Event], embedder: &Embedder,
    group: (&'static str, usize), queries: usize, seed: u64,
) -> Result<Group> {
    let (name, workspace) = group;
    let own: Vec<_> = events.iter().filter(|event| event.0 == workspace).collect();
    let tenant = login(store, data::tenant(workspace))?.tenant();
    let scope = ScopePath::parse(&data::scope(workspace))?;
    let mut random = Random::new(seed);
    let (mut times, mut mismatches) = (Vec::with_capacity(queries), 0);
    for _ in 0..queries {
        let words = 1 + random.below(8);
        let numbers = embedder.embed(&data::words(&mut random, words));
        let query = UnitVector::new(numbers.clone()).ok_or("a query has no direction")?;
        let started = Instant::now();
        let nearest = store.nearest(set, tenant, &scope, &query, LIMIT, 0.0)?;
        times.push(started.elapsed());
        let found: Vec<Uuid> = nearest.found.iter().map(|near| near.event_id).collect();
        mismatches += usize::from(!is_exact(&own, &numbers, &found));
    }
    Ok(Group { name, vectors: own.len(), queries, mismatches, search: Times::of(times) })
}

/// Workspaces with the most, the middle and the fewest events.
fn groups(events: &[Event]) -> Result<[(&'static str, usize); 3]> {
    let mut sizes = vec![0_usize; WORKSPACES];
    for (workspace, ..) in events {
        *sizes.get_mut(*workspace).ok_or("no such workspace")? += 1;
    }
    let mut order: Vec<usize> = (0..WORKSPACES).collect();
    order.sort_by_key(|workspace| Reverse(sizes.get(*workspace).copied()));
    let at = |place: usize| order.get(place).copied().ok_or("no such workspace");
    Ok([("largest", at(0)?), ("median", at(WORKSPACES / 2)?), ("smallest", at(WORKSPACES - 1)?)])
}

fn folder_bytes(dir: &Path) -> Result<u64> {
    let mut total = 0;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.metadata()?;
        total += if kind.is_dir() { folder_bytes(&entry.path())? } else { kind.len() };
    }
    Ok(total)
}

/// Recalls of each of these workspaces, and then of the first, as fast as a few clients can.
pub async fn peak_memory(
    args: &Args, dir: &Path, workspaces: &[usize], count: usize,
) -> Result<u64> {
    let url = provider::start(Duration::ZERO).await?;
    let server = Arc::new(Server::start_with(&args.server, dir, Some(&url))?);
    server.wait_searchable().await?;
    let workspace = *workspaces.first().ok_or("no workspace")?;
    for each in workspaces {
        let answer = server.ask(*each, "a").await?.ok_or("a recall failed")?;
        if answer.semantic != "ok" {
            return Err(format!("the vectors were not used: {}", answer.semantic).into());
        }
    }
    let shared = Arc::clone(&server);
    paced(count, 1_000, move |index, _| {
        let server = Arc::clone(&shared);
        async move {
            let mut random = Random::new(index as u64);
            let query = data::words(&mut random, 4);
            let answer = server.ask(workspace, &query).await?.ok_or("a recall failed")?;
            if answer.semantic != "ok" {
                return Err(format!("the vectors were not used: {}", answer.semantic).into());
            }
            Ok(())
        }
    })
    .await?;
    server.peak_rss_kib()
}

pub async fn run(args: &Args, results: &mut Vec<Measurement>) -> Result<()> {
    let (runs, count, queries) = if args.full { (5, 100_000, 700) } else { (1, 2_000, 50) };
    let embedder = Embedder::default();
    let filled = tempfile::tempdir_in(&args.fill_dir)?;
    let events = fill(filled.path(), count, &embedder)?;
    let groups = groups(&events)?;
    for run in 0..runs {
        let dir = copy_to_disk(filled.path(), &args.work_dir)?;
        let before = folder_bytes(dir.path())?;
        let options = Options { vectors: true, ..Options::default() };
        let store = Store::open(dir.path(), options)?;
        let started = Instant::now();
        let set = store_all(&store, &provider::space(), &events)?;
        let store_seconds = started.elapsed().as_secs_f64();
        let seed = SEED + 200 + run as u64;
        let mut measured = Vec::new();
        for group in groups {
            measured.push(search(&store, &set, &events, &embedder, group, queries, seed)?);
        }
        drop(store);
        let bytes = folder_bytes(dir.path())?.saturating_sub(before);
        let peak_rss_kib = peak_memory(args, dir.path(), &[groups[0].1], queries).await?;
        results.push(Measurement {
            run,
            events: count,
            dimension: DIMENSION,
            store_seconds,
            bytes_per_event: bytes / count as u64,
            groups: measured,
            peak_rss_kib,
        });
    }
    Ok(())
}

pub fn metrics(results: &[Measurement]) -> Value {
    let groups = || results.iter().flat_map(|run| &run.groups);
    let large = groups().filter(|group| group.name == "largest").map(|group| group.search.p95);
    #[allow(clippy::cast_precision_loss)]
    let memory = results.iter().map(|run| run.peak_rss_kib as f64 / 1_024.0);
    json!({
        "vector_runs": results.len(),
        "vector_events": results.iter().map(|run| run.events).min(),
        "vector_dimension": results.iter().map(|run| run.dimension).min(),
        "exact_mismatches": groups().map(|group| group.mismatches).sum::<usize>(),
        "vector_query_p95_ms": median(large),
        "vector_peak_rss_mib": largest(memory),
    })
}

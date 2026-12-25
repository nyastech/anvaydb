//! Compares batches over HTTP with an independent reference policy.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod support;

use std::collections::HashSet;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Instant;

use anvay_core::{Action, Grant, Principal, ScopePath, Timestamp};
use anvay_storage::{Options, Store};
use reqwest::Client;
use serde_json::{Value, json};
use support::{ACTOR, serve};
use tokio::task::JoinSet;
use uuid::Uuid;

// These match verification/V02b/workload.toml.
const SEED: u64 = 20_261_225;
const BATCHES: usize = 10_000;
const TENANTS: usize = 4;
const SCOPES: usize = 32;
const CLIENTS: usize = 8;

/// `SplitMix64`: small, seeded and stable across platforms.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        usize::try_from((z ^ (z >> 31)) % u64::try_from(limit).unwrap()).unwrap()
    }
}

/// Many are string prefixes or descendants of others. Numbers from `SCOPES` on
/// name scopes that never existed.
fn scope(index: usize) -> String {
    let base = format!("org:o/ws:{}", "a".repeat(index / 2 + 1));
    if index.is_multiple_of(2) { base } else { format!("{base}/user:x") }
}

fn token(tenant: usize) -> String {
    format!("0123456789abcdef0123456789abcde{tenant}")
}

/// Grants, and the reference: which (tenant, scope) pairs may be recalled.
fn grant_all(store: &Store, random: &mut Random) -> HashSet<(usize, usize)> {
    let mut reference = HashSet::new();
    let principal = Principal::parse(ACTOR).unwrap();
    for tenant in 0..TENANTS {
        let id = Uuid::now_v7();
        store.provision(id, &principal, &token(tenant), &[]).unwrap();
        for place in 0..SCOPES {
            // Only the first of these gives access now.
            let kind = random.below(8);
            let grant = Grant {
                principal: principal.clone(),
                scope: ScopePath::parse(&scope(place)).unwrap(),
                action: if kind == 1 { Action::Lookup } else { Action::Recall },
                expires_at: (kind == 2).then_some(Timestamp::from_micros(1_000)),
                revoked: kind == 3,
            };
            if kind != 4 {
                store.put_grant(id, &grant).unwrap();
            }
            if ![1, 2, 3, 4].contains(&kind) {
                reference.insert((tenant, place));
            }
        }
    }
    reference
}

/// One batch: the expected and given answer for every scope, and the time that
/// its access checks take.
type Batch = (Vec<(bool, Option<bool>)>, u64);

async fn ask(client: &Client, base: &str, tenant: usize, places: &[usize]) -> Vec<Option<bool>> {
    let scopes: Vec<String> = places.iter().map(|place| scope(*place)).collect();
    let request = client.post(format!("{base}/v1/recall/batch")).bearer_auth(token(tenant));
    let body = json!({ "scopes": scopes, "query": "alpha" });
    let response = request.json(&body).send().await.unwrap();
    let status = response.status();
    let answer: Value = response.json().await.unwrap();
    if status == 403 {
        return vec![Some(false); places.len()];
    }
    let results = answer["results"].as_array().cloned().unwrap_or_default();
    let decision = |(n, scope): (usize, &String)| {
        let entry = results.get(n)?;
        let denied = json!({ "scope": scope, "status": "denied" });
        if *entry == denied {
            return Some(false);
        }
        let answered = entry["layers"]["events"].is_array() && entry["scope"] == json!(scope);
        (entry["status"] == "ok" && answered).then_some(true)
    };
    scopes.iter().enumerate().map(decision).collect()
}

/// Nothing is written for a store in memory, whose timing does not count.
fn write_metrics(dir: &Path, batches: &[Batch]) {
    let kind = Command::new("stat").args(["-f", "-c", "%T"]).arg(dir).output().unwrap();
    if !kind.status.success() || [&b"tmpfs"[..], b"ramfs"].contains(&kind.stdout.trim_ascii()) {
        return;
    }
    let mut times: Vec<u64> = batches.iter().map(|batch| batch.1).collect();
    times.sort_unstable();
    let p95 = std::time::Duration::from_nanos(times[(times.len() * 95).div_ceil(100) - 1]);
    let entries = batches.iter().flat_map(|batch| &batch.0);
    let report = json!({
        "metrics": {
            "batches": batches.len(),
            "policy_mismatches": entries.filter(|(want, got)| *got != Some(*want)).count(),
            "batch_check_p95_ms": p95.as_secs_f64() * 1_000.0,
        },
        "batch_decisions": batches,
    });
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("v02b-metrics.json");
    std::fs::write(path, report.to_string()).unwrap();
}

/// The tenant and scopes of every batch, divided among the clients.
fn batches(random: &mut Random) -> Vec<Vec<(usize, Vec<usize>)>> {
    let mut work: Vec<Vec<(usize, Vec<usize>)>> = vec![Vec::new(); CLIENTS];
    for n in 0..BATCHES {
        let mut places = Vec::new();
        for _ in 0..=random.below(7) {
            let place = random.below(SCOPES + 4);
            if !places.contains(&place) {
                places.push(place);
            }
        }
        work[n % CLIENTS].push((random.below(TENANTS), places));
    }
    work
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v02b_08_ten_thousand_batches_match_the_reference_policy() {
    // Beside the build, since the system folder for temporary files may be in memory.
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let store = Arc::new(Store::open(dir.path(), Options::default()).unwrap());
    let mut random = Random(SEED);
    let reference = Arc::new(grant_all(&store, &mut random));
    let index = support::index(&store);
    while index.step().unwrap() != anvay_index::Progress::Idle {}
    drop(index);
    let base = serve(Arc::clone(&store)).await;
    let work = batches(&mut random);
    let mut running = JoinSet::new();
    for work in work {
        let (store, base, reference) = (Arc::clone(&store), base.clone(), Arc::clone(&reference));
        running.spawn(async move {
            let client = Client::new();
            let mut batches: Vec<Batch> = Vec::with_capacity(work.len());
            for (tenant, places) in work {
                let given = ask(&client, &base, tenant, &places).await;
                let expected = places.iter().map(|place| reference.contains(&(tenant, *place)));
                let entries = expected.zip(given).collect();
                let now = Timestamp::from_micros(2_000);
                let identity = store.authenticate(&token(tenant), now).unwrap();
                let started = Instant::now();
                for place in &places {
                    let scope = ScopePath::parse(&scope(*place)).unwrap();
                    let _ = store.check_access(&identity, &scope, Action::Recall, || now);
                }
                let time = u64::try_from(started.elapsed().as_nanos()).unwrap();
                batches.push((entries, time));
            }
            batches
        });
    }
    let done: Vec<Batch> = running.join_all().await.into_iter().flatten().collect();
    write_metrics(dir.path(), &done);
    let entries: Vec<_> = done.iter().flat_map(|batch| &batch.0).collect();
    let wrong = entries.iter().filter(|(want, got)| *got != Some(*want)).count();
    assert_eq!((done.len(), wrong), (BATCHES, 0));
    // Guards against a workload that only tests one answer.
    let allowed = entries.iter().filter(|entry| entry.0).count();
    assert!(allowed > entries.len() / 5 && allowed < entries.len() * 4 / 5, "{allowed}");
}

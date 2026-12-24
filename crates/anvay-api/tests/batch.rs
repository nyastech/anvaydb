//! Recall of several scopes at once over HTTP.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

#[path = "support/provider.rs"]
mod provider;
#[path = "support/recalls.rs"]
mod recalls;
mod support;

use std::sync::Arc;
use std::time::Duration;

use anvay_core::{Action, Grant, Principal, ScopePath};
use anvay_storage::{Options, Store};
use provider::Provider;
use recalls::{FAR, complete, ids, post};
use reqwest::Response;
use serde_json::{Value, json};
use support::{
    ACTOR, Server, TOKEN, assert_error, assert_hidden, body, capture, command, event_id,
};
use tempfile::tempdir;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep};
use uuid::Uuid;

const PEERS: usize = 7;

/// A server whose caller may use `PEERS` scopes, and one of another tenant.
struct Shared {
    dir: tempfile::TempDir,
    provider: Arc<Provider>,
}

fn peer(n: usize) -> String {
    format!("org:demo/ws:p{n}")
}

const OTHER: &str = "fedcba9876543210fedcba9876543210";

fn grant(scope: &str, action: Action) -> Grant {
    Grant {
        principal: Principal::parse(ACTOR).unwrap(),
        scope: ScopePath::parse(scope).unwrap(),
        action,
        expires_at: None,
        revoked: false,
    }
}

impl Shared {
    async fn new() -> Self {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path(), Options::default()).unwrap();
        let mut grants: Vec<Grant> = (0..PEERS)
            .flat_map(|n| [Action::Capture, Action::Recall].map(|action| grant(&peer(n), action)))
            .collect();
        grants.push(grant("org:demo/ws:hidden", Action::Capture));
        grants.push(grant("org:demo/ws:seen", Action::Lookup));
        let actor = Principal::parse(ACTOR).unwrap();
        for token in [TOKEN, OTHER] {
            store.provision(Uuid::now_v7(), &actor, token, &grants).unwrap();
        }
        Self { dir, provider: Provider::start().await }
    }

    fn start(&self) -> Server {
        let mut command = command(self.dir.path());
        self.provider.configure(&mut command);
        Server::spawn(command)
    }
}

async fn put(base: &str, token: &str, scope: &str, key: &str, text: &str) -> String {
    let mut event = body(key, text);
    event["scope"] = json!(scope);
    event_id(capture(base, token, &event).await).await
}

async fn batch(base: &str, token: &str, scopes: &[String], query: &str) -> Response {
    post(base, token, "recall/batch", &json!({"scopes": scopes, "query": query})).await
}

/// Asks until every permitted scope is complete.
async fn whole_batch(base: &str, token: &str, scopes: &[String], query: &str) -> Vec<Value> {
    let deadline = Instant::now() + Duration::from_secs(FAR);
    loop {
        let response = batch(base, token, scopes, query).await;
        let status = response.status();
        let answer: Value = response.json().await.unwrap();
        if status == 200 {
            let results = answer["results"].as_array().unwrap().clone();
            if results.iter().all(|entry| entry["status"] == "denied" || complete(entry)) {
                return results;
            }
        }
        assert!(Instant::now() < deadline, "{answer}");
        sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn v02b_01_02_03_05_denied_scopes_look_alike_and_change_nothing() {
    let shared = Shared::new().await;
    let server = shared.start();
    put(&server.base, TOKEN, &peer(0), "a", "red car").await;
    put(&server.base, TOKEN, &peer(1), "b", "blue automobile").await;
    // Only capture, only lookup, unknown, a longer name, a parent and a child.
    let denied = ["ws:hidden", "ws:seen", "ws:unknown", "ws:p01", "ws:p0/ws:x"]
        .map(|scope| format!("org:demo/{scope}"));
    let mut scopes = denied.to_vec();
    scopes.insert(1, peer(0));
    scopes.push(peer(1));
    let results = whole_batch(&server.base, TOKEN, &scopes, "car").await;
    for (entry, scope) in results.iter().zip(&scopes) {
        if denied.contains(scope) {
            assert_eq!(*entry, json!({"scope": scope, "status": "denied"}));
        } else {
            assert_eq!((&entry["scope"], ids(entry).len()), (&json!(scope), 1));
        }
    }
    let answer =
        || async { batch(&server.base, TOKEN, &scopes, "car").await.bytes().await.unwrap() };
    let before = answer().await;
    for n in 0..5 {
        put(&server.base, TOKEN, &denied[0], &n.to_string(), "red car").await;
        // Before, while and after the new event is indexed.
        for _ in 0..8 {
            assert_eq!(answer().await, before);
            sleep(Duration::from_millis(25)).await;
        }
    }
    sleep(Duration::from_secs(1)).await;
    assert_eq!(answer().await, before);
    let refused = batch(&server.base, TOKEN, &denied, "car").await;
    let refused = assert_error(refused, 403, "FORBIDDEN").await;
    let single = json!({"scope": denied[0], "query": "car"});
    let single = post(&server.base, TOKEN, "recall", &single).await;
    assert_eq!(refused, assert_error(single, 403, "FORBIDDEN").await);
    assert_hidden(&[refused], &denied);
}

#[tokio::test]
async fn v02b_06_tenants_with_the_same_scope_names_see_only_their_own_events() {
    let shared = Shared::new().await;
    let server = shared.start();
    let scopes: Vec<String> = (0..PEERS).map(peer).collect();
    let mut own = Vec::new();
    for (token, name) in [(TOKEN, "one"), (OTHER, "two")] {
        let mut ids = Vec::new();
        for (n, scope) in scopes.iter().enumerate() {
            ids.push(put(&server.base, token, scope, &format!("{name}{n}"), "red car").await);
        }
        own.push(ids);
    }
    for (token, expected) in [TOKEN, OTHER].into_iter().zip(&own) {
        let results = whole_batch(&server.base, token, &scopes, "automobile").await;
        let found: Vec<String> = results.iter().flat_map(ids).collect();
        assert_eq!(found, *expected);
    }
}

#[tokio::test]
async fn v02b_07_a_query_that_is_denied_everywhere_is_not_sent_to_the_provider() {
    let shared = Shared::new().await;
    let server = shared.start();
    let denied = ["org:demo/ws:hidden".to_owned(), "org:demo/ws:unknown".to_owned()];
    let response = batch(&server.base, TOKEN, &denied, "secret question").await;
    assert_error(response, 403, "FORBIDDEN").await;
    let single = json!({"scope": denied[0], "query": "secret question"});
    let response = post(&server.base, TOKEN, "recall", &single).await;
    assert_error(response, 403, "FORBIDDEN").await;
    assert_eq!(shared.provider.requests.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn v09b_05_07_08_a_batch_equals_single_recalls_and_embeds_the_query_once() {
    let shared = Shared::new().await;
    let server = shared.start();
    let long = "é€😀 car ".repeat(400);
    let mut scopes: Vec<String> = (0..PEERS).map(peer).collect();
    for (n, scope) in scopes.iter().enumerate() {
        for m in 0..=n {
            let text = if m % 2 == 0 { "red automobile" } else { &long };
            put(&server.base, TOKEN, scope, &format!("{n}-{m}"), text).await;
        }
    }
    scopes.reverse();
    whole_batch(&server.base, TOKEN, &scopes, "car").await;
    let question = "a car once";
    for budget in [0, 700, 70_000] {
        let before = shared.provider.sent(question);
        let budgets = json!({"max_text_bytes": budget});
        let body = json!({"scopes": scopes, "query": question, "budgets": budgets});
        let response = post(&server.base, TOKEN, "recall/batch", &body).await;
        let answer: Value = response.json().await.unwrap();
        assert_eq!(shared.provider.sent(question), before + 1);
        let results = answer["results"].as_array().unwrap();
        assert_eq!(results.len(), scopes.len());
        for (entry, scope) in results.iter().zip(&scopes) {
            let budgets = json!({"max_text_bytes": budget / scopes.len()});
            let body = json!({"scope": scope, "query": question, "budgets": budgets});
            let single = post(&server.base, TOKEN, "recall", &body).await;
            let mut single: Value = single.json().await.unwrap();
            single["scope"] = json!(scope);
            single["status"] = json!("ok");
            assert_eq!(*entry, single);
            let events = entry["layers"]["events"].as_array().unwrap();
            let length = |event: &Value| event["text"].as_str().unwrap().len();
            assert!(events.iter().map(length).sum::<usize>() <= budget / scopes.len());
            for event in events {
                assert_eq!(event["scope"], json!(scope));
                assert!(event["truncated"] == true || length(event) >= "red automobile".len());
            }
        }
    }
}

#[tokio::test]
async fn v09b_06_batches_outside_the_limits_are_refused() {
    let shared = Shared::new().await;
    let server = shared.start();
    let peers = |count: usize| (0..count).map(peer).collect::<Vec<_>>();
    for scopes in [peers(1), peers(7)] {
        whole_batch(&server.base, TOKEN, &scopes, "car").await;
    }
    let limited = |scopes: &[String], events: u64| {
        let budgets = json!({"per_layer_limits": {"events": events}});
        json!({"scopes": scopes, "query": "car", "budgets": budgets})
    };
    let accepted = [limited(&peers(2), 50), limited(&peers(7), 14), limited(&peers(7), 0)];
    for body in accepted {
        assert_eq!(post(&server.base, TOKEN, "recall/batch", &body).await.status(), 200);
    }
    let twice = [peer(0), peer(1), peer(0)];
    for body in [
        limited(&[], 1),
        limited(&peers(8), 1),
        limited(&twice, 1),
        limited(&peers(3), 34),
        limited(&peers(1), 51),
        json!({"scopes": peer(0), "query": "car"}),
        json!({"scopes": peers(1), "scope": peer(0), "query": "car"}),
        json!({"scopes": peers(1), "query": " "}),
    ] {
        let response = post(&server.base, TOKEN, "recall/batch", &body).await;
        assert_error(response, 400, "INVALID_REQUEST").await;
    }
    // Events that are not asked for do not count.
    let facts = json!({"scopes": peers(7), "query": "car", "include": ["facts"]});
    assert_eq!(post(&server.base, TOKEN, "recall/batch", &facts).await.status(), 200);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn v09b_09_one_callers_batches_stay_within_memory_and_others_are_served() {
    let shared = Shared::new().await;
    let server = shared.start();
    // Each of these takes six bytes in a reply.
    let long = format!("car {}", "\u{1}".repeat(100_000));
    let scopes: Vec<String> = (0..PEERS).map(peer).collect();
    for scope in &scopes {
        for n in 0..3 {
            put(&server.base, TOKEN, scope, &format!("{scope}{n}"), &long).await;
        }
    }
    put(&server.base, OTHER, &peer(0), "other", "red car").await;
    whole_batch(&server.base, OTHER, &scopes[..1], "car").await;
    let body = json!({"scopes": scopes, "query": "car", "budgets": {"max_text_bytes": 262_144}});
    // One client, since making hundreds would keep this test busy for seconds.
    let client = reqwest::Client::new();
    let mut running = JoinSet::new();
    for _ in 0..300 {
        let request = client.post(format!("{}/v1/recall/batch", server.base));
        let request = request.bearer_auth(TOKEN).json(&body);
        running.spawn(async move { request.send().await.unwrap() });
    }
    for n in 0..10 {
        let started = Instant::now();
        put(&server.base, OTHER, &peer(0), &format!("n{n}"), "red car").await;
        let response = batch(&server.base, OTHER, &scopes[..1], "car").await;
        assert_eq!(response.status(), 200);
        assert!(started.elapsed() < Duration::from_secs(6));
    }
    let replies = running.join_all().await;
    // None has been read yet, so the server still holds what does not fit elsewhere.
    assert!(replies.iter().all(|reply| [200, 503].contains(&reply.status().as_u16())));
    let answered = replies.iter().filter(|reply| reply.status() == 200).count();
    assert!(answered > 10, "{answered}");
    let status = std::fs::read_to_string(format!("/proc/{}/status", server.id())).unwrap();
    let peak = status.lines().find_map(|line| line.strip_prefix("VmHWM:")).unwrap();
    let peak: usize = peak.split_whitespace().next().unwrap().parse().unwrap();
    assert!(peak < 384 * 1024, "{peak} KiB");
}

//! Recall by meaning, and of several scopes at once, over HTTP.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

#[path = "support/provider.rs"]
mod provider;
mod support;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anvay_core::{Action, Grant, Principal, ScopePath, Timestamp};
use anvay_storage::{Options, Store};
use provider::{Behaviour, KEY, Provider};
use reqwest::{Client, Response};
use serde_json::{Value, json};
use support::{
    ACTOR, SCOPE, Server, TOKEN, assert_error, assert_hidden, body, capture, command, event_id,
};
use tempfile::tempdir;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep};
use uuid::Uuid;

const PEERS: usize = 7;
const FAR: u64 = 15;

fn start(dir: &Path, provider: Option<&Provider>) -> Server {
    let mut command = command(dir);
    command.args(["--profile", "demo"]).env("ANVAY_DEMO_TOKEN", TOKEN);
    if let Some(provider) = provider {
        provider.configure(&mut command);
    }
    Server::spawn(command)
}

async fn post(base: &str, token: &str, path: &str, body: &Value) -> Response {
    let request = Client::new().post(format!("{base}/v1/{path}")).bearer_auth(token);
    request.json(body).send().await.unwrap()
}

async fn ask(base: &str, query: &str) -> Value {
    let response = post(base, TOKEN, "recall", &json!({"scope": SCOPE, "query": query})).await;
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

fn ids(answer: &Value) -> Vec<String> {
    let events = answer["layers"]["events"].as_array().unwrap();
    events.iter().map(|event| event["id"].as_str().unwrap().to_owned()).collect()
}

/// Asks until the answer is as wanted.
async fn ask_until(base: &str, query: &str, wanted: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(FAR);
    loop {
        let response = post(base, TOKEN, "recall", &json!({"scope": SCOPE, "query": query})).await;
        let status = response.status();
        let answer: Value = response.json().await.unwrap();
        if status == 200 && wanted(&answer) {
            return answer;
        }
        assert!(Instant::now() < deadline, "{answer}");
        sleep(Duration::from_millis(20)).await;
    }
}

fn complete(answer: &Value) -> bool {
    answer["semantic"] == "ok" && answer["index"]["up_to_date"] == true
}

async fn add(base: &str, key: &str, text: &str) -> String {
    event_id(capture(base, TOKEN, &body(key, text)).await).await
}

#[tokio::test]
async fn v09b_02_04_other_words_for_the_same_thing_and_exact_ids_are_found() {
    let dir = tempdir().unwrap();
    let provider = Provider::start().await;
    provider.set(Behaviour::Slow(Duration::from_millis(700)));
    let server = start(dir.path(), Some(&provider));
    let car = add(&server.base, "1", "red car ref-77031").await;
    add(&server.base, "2", "green tree").await;
    // Its words are searchable before its vector is there.
    let early = ask_until(&server.base, "car", |answer| !ids(answer).is_empty()).await;
    assert_eq!((ids(&early), &early["semantic"]), (vec![car.clone()], &json!("partial")));
    provider.set(Behaviour::Work);
    ask_until(&server.base, "car", complete).await;
    for query in ["automobile", "ref-77031"] {
        assert_eq!(ids(&ask(&server.base, query).await)[0], car, "{query}");
    }
    let new = add(&server.base, "3", "yellow automobile").await;
    let found =
        ask_until(&server.base, "car", |answer| complete(answer) && ids(answer).contains(&new));
    assert_eq!(ids(&found.await).len(), 2);
}

#[tokio::test]
async fn v09b_03_without_an_answer_in_time_recall_equals_text_search() {
    let dir = tempdir().unwrap();
    let provider = Provider::start().await;
    let server = start(dir.path(), Some(&provider));
    for (n, text) in ["red car", "red automobile", "car car tree", "tree"].iter().enumerate() {
        add(&server.base, &n.to_string(), text).await;
    }
    ask_until(&server.base, "car tree", complete).await;
    let hybrid = ask(&server.base, "car tree").await;
    for behaviour in [Behaviour::Status(500), Behaviour::Slow(Duration::from_secs(9))] {
        provider.set(behaviour);
        let started = Instant::now();
        let answer = ask(&server.base, "car tree").await;
        assert!(started.elapsed() < Duration::from_millis(1_200));
        assert_eq!(answer["semantic"], "unavailable");
        assert_ne!(answer["layers"], hybrid["layers"]);
        provider.set(Behaviour::Work);
        assert_eq!(text_only(dir.path(), "car tree").await["layers"], answer["layers"]);
    }
}

/// Asks a second server without a provider about a copy of the store.
async fn text_only(dir: &Path, query: &str) -> Value {
    let copy = tempdir().unwrap();
    let from = dir.join(".");
    let status = std::process::Command::new("cp").arg("-a").arg(from).arg(copy.path()).status();
    assert!(status.unwrap().success());
    let server = start(copy.path(), None);
    let ready = |answer: &Value| answer["index"]["up_to_date"] == true;
    let answer = ask_until(&server.base, query, ready).await;
    assert_eq!(answer["semantic"], "off");
    answer
}

#[tokio::test]
async fn v06a_12_without_a_provider_nothing_is_sent_and_only_words_count() {
    let dir = tempdir().unwrap();
    let provider = Provider::start().await;
    // A new store, then one that has vectors.
    for round in 0..2 {
        let server = start(dir.path(), None);
        add(&server.base, &format!("car{round}"), "red car").await;
        let answer = ask_until(&server.base, "car", |answer| {
            answer["index"]["up_to_date"] == true && ids(answer).len() == round + 1
        });
        assert_eq!(answer.await["semantic"], "off");
        assert_eq!(ids(&ask(&server.base, "automobile").await), Vec::<String>::new());
        assert_eq!(provider.requests.lock().unwrap().len(), 0);
        drop(server);
        let server = start(dir.path(), Some(&provider));
        ask_until(&server.base, "automobile", |a| complete(a) && ids(a).len() == round + 1).await;
        drop(server);
        provider.requests.lock().unwrap().clear();
    }
}

#[tokio::test]
async fn v06a_07_an_outage_stops_neither_captures_nor_recall_and_the_backlog_drains() {
    let dir = tempdir().unwrap();
    let provider = Provider::start().await;
    let server = start(dir.path(), Some(&provider));
    let outages =
        [Behaviour::Status(429), Behaviour::Status(500), Behaviour::Slow(Duration::from_secs(60))];
    for (n, outage) in outages.into_iter().enumerate() {
        provider.set(outage);
        let started = Instant::now();
        for m in 0..20 {
            add(&server.base, &format!("{n}-{m}"), &format!("car w{n}w{m}")).await;
        }
        assert!(started.elapsed() < Duration::from_secs(5));
        let query = format!("w{n}w7");
        let found = ask_until(&server.base, &query, |answer| !ids(answer).is_empty()).await;
        assert_eq!((ids(&found).len(), &found["semantic"]), (1, &json!("unavailable")));
    }
    // The last call still hangs, and is given up after 30 seconds. A restart is
    // quicker, and must not lose the backlog either.
    drop(server);
    provider.set(Behaviour::Work);
    let server = start(dir.path(), Some(&provider));
    ask_until(&server.base, "automobile", |a| complete(a) && ids(a).len() == 10).await;
}

#[tokio::test]
async fn v06a_06_kills_at_any_moment_leave_one_vector_for_every_event() {
    let dir = tempdir().unwrap();
    let provider = Provider::start().await;
    provider.set(Behaviour::Slow(Duration::from_millis(15)));
    let mut captured = 0;
    for round in 0..12_u64 {
        let server = start(dir.path(), Some(&provider));
        for n in 0..15 {
            add(&server.base, &format!("{round}-{n}"), &format!("car w{round}w{n}")).await;
            captured += 1;
        }
        // From before the first call to after several of them.
        sleep(Duration::from_millis(round * 53 % 700)).await;
        drop(server);
    }
    let entries = |store: &Store| {
        let tenant = store.authenticate(TOKEN, Timestamp::from_micros(0)).unwrap().tenant();
        let sets = store.vector_sets().unwrap();
        assert_eq!(sets.len(), 1);
        let entries = store.vector_entries(&sets[0], tenant).unwrap();
        (entries, sets[0].clone(), tenant)
    };
    let server = start(dir.path(), Some(&provider));
    ask_until(&server.base, "car", complete).await;
    drop(server);
    let store = Store::open(dir.path(), Options::default()).unwrap();
    let (followed, set, tenant) = entries(&store);
    assert_eq!(followed.len(), captured);
    for (id, sequence) in &followed {
        assert_eq!(store.event_revision(tenant, *id).unwrap(), Some(*sequence));
    }
    store.drop_vector_set(&set).unwrap();
    drop(store);
    let server = start(dir.path(), Some(&provider));
    ask_until(&server.base, "car", complete).await;
    drop(server);
    assert_eq!(entries(&Store::open(dir.path(), Options::default()).unwrap()).0, followed);
}

#[test]
fn v06a_10_impossible_settings_are_refused_before_anything_is_written() {
    for (url, model, dimension, words) in [
        ("http://example.com/embeddings", "m", "3", "https"),
        ("https://example.com/embeddings", " ", "3", "model"),
        ("https://example.com/embeddings", "m", "0", "dimension"),
        ("https://example.com/embeddings", "m", "", "dimension"),
        ("https://example.com/embeddings", "m", "many", "dimension"),
        ("nonsense", "m", "3", "URL"),
    ] {
        let dir = tempdir().unwrap();
        let mut command = command(&dir.path().join("data"));
        command.env("ANVAY_EMBEDDING_KEY", KEY).env("ANVAY_EMBEDDING_URL", url);
        command.env("ANVAY_EMBEDDING_MODEL", model).stderr(std::process::Stdio::piped());
        if !dimension.is_empty() {
            command.env("ANVAY_EMBEDDING_DIMENSION", dimension);
        }
        let output = command.output().unwrap();
        let message = String::from_utf8(output.stderr).unwrap();
        assert!(!output.status.success());
        assert!(message.contains(words) && !message.contains(KEY), "{message}");
        assert!(!dir.path().join("data").exists());
    }
}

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
    let long = "car \u{1} ".repeat(40_000);
    let scopes: Vec<String> = (0..PEERS).map(peer).collect();
    for scope in &scopes {
        for n in 0..3 {
            put(&server.base, TOKEN, scope, &format!("{scope}{n}"), &long).await;
        }
    }
    put(&server.base, OTHER, &peer(0), "other", "red car").await;
    whole_batch(&server.base, OTHER, &scopes[..1], "car").await;
    let body = json!({"scopes": scopes, "query": "car", "budgets": {"max_text_bytes": 262_144}});
    let mut running = JoinSet::new();
    for _ in 0..120 {
        let (base, body) = (server.base.clone(), body.clone());
        running.spawn(async move { post(&base, TOKEN, "recall/batch", &body).await.status() });
    }
    for n in 0..10 {
        let started = Instant::now();
        put(&server.base, OTHER, &peer(0), &format!("n{n}"), "red car").await;
        let response = batch(&server.base, OTHER, &scopes[..1], "car").await;
        assert_eq!(response.status(), 200);
        assert!(started.elapsed() < Duration::from_secs(6));
    }
    while let Some(status) = running.join_next().await {
        assert!([200, 503].contains(&status.unwrap().as_u16()));
    }
    let status = std::fs::read_to_string(format!("/proc/{}/status", server.id())).unwrap();
    let peak = status.lines().find_map(|line| line.strip_prefix("VmHWM:")).unwrap();
    let peak: usize = peak.split_whitespace().next().unwrap().parse().unwrap();
    assert!(peak < 512 * 1024, "{peak} KiB");
}

//! Recall by meaning over HTTP.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

#[path = "support/provider.rs"]
mod provider;
#[path = "support/recalls.rs"]
mod recalls;
mod support;

use std::path::Path;
use std::time::Duration;

use anvay_core::{ScopePath, Timestamp};
use anvay_storage::{Near, Options, Store, UnitVector, VectorSet};
use provider::{Behaviour, DIMENSION, KEY, Provider};
use recalls::{FAR, add, ask, ask_until, complete, ids, post, start};
use serde_json::{Value, json};
use support::{SCOPE, Server, TOKEN, command};
use tempfile::tempdir;
use tokio::time::{Instant, sleep};
use uuid::Uuid;

#[tokio::test]
async fn v09b_02_04_other_words_for_the_same_thing_and_exact_ids_are_found() {
    let dir = tempdir().unwrap();
    let provider = Provider::start().await;
    // The query gets a vector, and the events do not yet.
    provider.set(Behaviour::Only("car"));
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
        [Behaviour::Status(429), Behaviour::Status(500), Behaviour::Slow(Duration::from_secs(3))];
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
        // The outage must have met the server's own calls, and not only queries.
        let deadline = Instant::now() + Duration::from_secs(FAR);
        provider.requests.lock().unwrap().clear();
        while !provider.requests.lock().unwrap().iter().flatten().any(|t| t.starts_with("car w")) {
            assert!(Instant::now() < deadline);
            sleep(Duration::from_millis(20)).await;
        }
    }
    // The same server goes on by itself.
    provider.set(Behaviour::Work);
    ask_until(&server.base, "automobile", |a| complete(a) && ids(a).len() == 10).await;
}

type Entries = Vec<(Uuid, u64)>;

/// The only set of vectors in the store, with its events and the change that each
/// vector was made after.
fn entries(store: &Store) -> (Entries, VectorSet, Uuid) {
    let tenant = store.authenticate(TOKEN, Timestamp::from_micros(0)).unwrap().tenant();
    let sets = store.vector_sets().unwrap();
    assert_eq!(sets.len(), 1);
    (store.vector_entries(&sets[0], tenant).unwrap(), sets[0].clone(), tenant)
}

/// The similarities to every axis, which are the numbers of each vector.
fn vectors(store: &Store, set: &VectorSet, tenant: Uuid) -> Vec<Vec<Near>> {
    let scope = ScopePath::parse(SCOPE).unwrap();
    let near = |axis| {
        let mut numbers = vec![0.0; DIMENSION];
        numbers[axis] = 1.0;
        let axis = UnitVector::new(numbers).unwrap();
        store.nearest(set, tenant, &scope, &axis, 1_000, -2.0).unwrap().found
    };
    (0..DIMENSION).map(near).collect()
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
    let server = start(dir.path(), Some(&provider));
    ask_until(&server.base, "car", complete).await;
    drop(server);
    let store = Store::open(dir.path(), Options::default()).unwrap();
    let (followed, set, tenant) = entries(&store);
    assert_eq!(followed.len(), captured);
    for (id, sequence) in &followed {
        assert_eq!(store.event_revision(tenant, *id).unwrap(), Some(*sequence));
    }
    let kept = vectors(&store, &set, tenant);
    assert!(kept.iter().all(|near| near.len() == captured));
    store.drop_vector_set(&set).unwrap();
    drop(store);
    let server = start(dir.path(), Some(&provider));
    ask_until(&server.base, "car", complete).await;
    drop(server);
    let store = Store::open(dir.path(), Options::default()).unwrap();
    let (fresh, set, tenant) = entries(&store);
    assert_eq!(fresh, followed);
    assert_eq!(vectors(&store, &set, tenant), kept);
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

#[tokio::test]
async fn a_recall_that_wants_no_events_does_not_send_its_query() {
    let dir = tempdir().unwrap();
    let provider = Provider::start().await;
    let server = start(dir.path(), Some(&provider));
    add(&server.base, "1", "red car").await;
    ask_until(&server.base, "car", complete).await;
    for part in
        [json!({"include": ["facts"]}), json!({"budgets": {"per_layer_limits": {"events": 0}}})]
    {
        let mut body = json!({"scope": SCOPE, "query": "secret"});
        body.as_object_mut().unwrap().extend(part.as_object().unwrap().clone());
        let answer = post(&server.base, TOKEN, "recall", &body).await;
        assert_eq!(answer.status(), 200);
        assert_eq!(answer.json::<Value>().await.unwrap()["semantic"], "ok");
    }
    assert_eq!(provider.sent("secret"), 0);
}

#[tokio::test]
async fn texts_do_not_go_through_a_proxy_from_the_environment() {
    let dir = tempdir().unwrap();
    let (provider, proxy) = (Provider::start().await, Provider::start().await);
    let mut command = command(dir.path());
    command.args(["--profile", "demo"]).env("ANVAY_DEMO_TOKEN", TOKEN);
    provider.configure(&mut command);
    for name in ["HTTP_PROXY", "http_proxy", "HTTPS_PROXY", "https_proxy", "ALL_PROXY"] {
        command.env(name, proxy.url.trim_end_matches("/embeddings"));
    }
    command.env_remove("NO_PROXY").env_remove("no_proxy");
    let server = Server::spawn(command);
    add(&server.base, "1", "red car").await;
    ask_until(&server.base, "automobile", |answer| complete(answer) && ids(answer).len() == 1)
        .await;
    assert_eq!(proxy.requests.lock().unwrap().len(), 0);
}

#[test]
fn the_help_text_does_not_show_the_configured_address() {
    let mut help = std::process::Command::new(env!("CARGO_BIN_EXE_anvaydb"));
    help.args(["serve", "--help"]).env("ANVAY_EMBEDDING_URL", "https://example.com/?key=secret");
    let output = help.output().unwrap();
    assert!(output.status.success());
    assert!(!String::from_utf8(output.stdout).unwrap().contains("secret"));
}

//! Erasing events over HTTP, against real server processes.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
// Each test tells one story from start to end.
#![allow(clippy::too_many_lines)]

#[path = "support/provider.rs"]
mod provider;
#[path = "support/recalls.rs"]
mod recalls;
mod support;

use std::path::Path;
use std::time::Duration;

use anvay_core::{Action, Grant, Principal, ScopePath, Timestamp};
use anvay_storage::{Options, Store};
use provider::{Behaviour, Provider};
use recalls::{add, ask, ask_until, complete, ids, post, start};
use reqwest::{Client, Response};
use serde_json::{Value, json};
use support::{SCOPE, Server, TOKEN, assert_error, assert_hidden, body, capture, lookup};
use tempfile::tempdir;
use tokio::time::{Instant, sleep};
use uuid::Uuid;

const STRANGER: &str = "fedcba9876543210fedcba9876543210";

async fn erase(base: &str, events: &[&str]) -> Value {
    let body = json!({"scope": SCOPE, "event_ids": events});
    let response = post(base, TOKEN, "events/erase", &body).await;
    assert_eq!(response.status(), 202);
    response.json().await.unwrap()
}

async fn erasure(base: &str, token: &str, id: &str) -> Response {
    let request = Client::new().get(format!("{base}/v1/erasures/{id}"));
    request.bearer_auth(token).send().await.unwrap()
}

/// Waits until no file has what was erased.
async fn finished(base: &str, erased: &Value) -> Value {
    let id = erased["erasures"][0].as_str().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let state: Value = erasure(base, TOKEN, id).await.json().await.unwrap();
        if state["status"] == "complete" {
            return state;
        }
        assert_eq!((&state["status"], &state["completed_at"]), (&json!("purging"), &Value::Null));
        assert!(Instant::now() < deadline, "{state}");
        sleep(Duration::from_millis(20)).await;
    }
}

fn fact(subject: &str, value: &str, sources: &[&str]) -> Value {
    json!({
        "scope": SCOPE, "subject": subject, "predicate": "budget", "value": value,
        "verified": true, "valid": {"from": "2026-01-01T00:00:00Z"}, "sources": sources,
    })
}

async fn claims(base: &str, subject: &str) -> usize {
    let question = json!({"scope": SCOPE, "subject": subject});
    let response = post(base, TOKEN, "facts/ask", &question).await;
    assert_eq!(response.status(), 200);
    let answer: Value = response.json().await.unwrap();
    answer["claims"].as_array().unwrap().len()
}

fn files_with(dir: &Path, wanted: &str) -> Vec<String> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files_with(&path, wanted));
        } else if let Ok(bytes) = std::fs::read(&path)
            && bytes.windows(wanted.len()).any(|part| part == wanted.as_bytes())
        {
            found.push(path.display().to_string());
        }
    }
    found
}

#[tokio::test]
async fn v10a_01_07_12_no_request_finds_an_erased_event_and_no_file_has_it() {
    let dir = tempdir().unwrap();
    let provider = Provider::start().await;
    let server = start(dir.path(), Some(&provider));
    let base = &server.base;
    let gone = add(base, "1", "red car q8Zr2Hf4").await;
    let kept = add(base, "2", "red automobile").await;
    for new in [fact("n3Xs6Lc1", "v5Kd9Wq3", &[&gone]), fact("atlas", "red", &[&gone, &kept])] {
        assert_eq!(post(base, TOKEN, "facts", &new).await.status(), 201);
    }
    let both = |answer: &Value| complete(answer) && ids(answer).len() == 2;
    ask_until(base, "car", both).await;
    ask_until(base, "v5Kd9Wq3", |answer| answer["layers"]["facts"].as_array().unwrap().len() == 1)
        .await;

    let erased = erase(base, &[&gone]).await;
    assert_eq!((&erased["erased"], &erased["not_found"]), (&json!(1), &json!([])));
    for wait in [false, true] {
        if wait {
            let state = finished(base, &erased).await;
            assert_eq!((&state["events"], &state["scope"]), (&json!(1), &json!(SCOPE)));
            assert!(state["completed_at"].is_string());
        }
        for query in ["q8Zr2Hf4", "car", "v5Kd9Wq3", "n3Xs6Lc1"] {
            let answer = ask(base, query).await.to_string();
            let private = [gone.as_str(), "q8Zr2Hf4", "v5Kd9Wq3", "n3Xs6Lc1"];
            assert!(!private.iter().any(|private| answer.contains(private)), "{query}: {answer}");
        }
        assert_eq!(ids(&ask(base, "car").await), [kept.as_str()]);
        assert_eq!((claims(base, "n3Xs6Lc1").await, claims(base, "atlas").await), (0, 1));
        assert_error(lookup(base, TOKEN, &gone).await, 404, "NOT_FOUND").await;
        let status = Client::new().get(format!("{base}/v1/events/{gone}/status"));
        let status = status.bearer_auth(TOKEN).send().await.unwrap();
        assert_error(status, 404, "NOT_FOUND").await;
        let cites = post(base, TOKEN, "facts", &fact("new", "x", &[&gone])).await;
        assert_eq!(cites.status(), 400);
        let retry = capture(base, TOKEN, &body("1", "red car q8Zr2Hf4")).await;
        assert_hidden(&[assert_error(retry, 409, "ERASED").await], std::slice::from_ref(&gone));
        let again = erase(base, &[&gone]).await;
        assert_eq!((&again["erasures"], &again["erased"]), (&erased["erasures"], &json!(0)));
    }
    let private = ["q8Zr2Hf4", "v5Kd9Wq3", "n3Xs6Lc1"];
    let left: Vec<_> = private.iter().flat_map(|text| files_with(dir.path(), text)).collect();
    assert_eq!(left, Vec::<String>::new());
}

#[tokio::test]
async fn v10a_09_a_vector_that_arrives_after_the_erasure_is_not_kept() {
    let dir = tempdir().unwrap();
    let provider = Provider::start().await;
    provider.set(Behaviour::Slow(Duration::from_millis(500)));
    let server = start(dir.path(), Some(&provider));
    let gone = add(&server.base, "1", "red car").await;
    let deadline = Instant::now() + Duration::from_secs(15);
    while provider.sent("red car") == 0 {
        assert!(Instant::now() < deadline);
        sleep(Duration::from_millis(5)).await;
    }
    let erased = erase(&server.base, &[&gone]).await;
    sleep(Duration::from_millis(700)).await;
    provider.set(Behaviour::Work);
    finished(&server.base, &erased).await;
    let kept = add(&server.base, "2", "red automobile").await;
    let answer = ask_until(&server.base, "car", complete).await;
    assert_eq!(ids(&answer), [kept]);
    drop(server);
    let options = Options { vectors: true, ..Options::default() };
    let store = Store::open(dir.path(), options).unwrap();
    let tenant = store.authenticate(TOKEN, Timestamp::from_micros(0)).unwrap().tenant();
    let set = store.vector_set(&anvay_storage::VectorSpace {
        model: "test".into(),
        version: "1".into(),
        dimension: provider::DIMENSION,
    });
    assert_eq!(store.vector_entries(&set.unwrap(), tenant).unwrap().len(), 1);
}

#[tokio::test]
async fn v10a_11_13_an_erasure_survives_kills_while_other_events_arrive() {
    let dir = tempdir().unwrap();
    let mut server = Server::start(dir.path());
    let mut kept = Vec::new();
    let mut erasures: Vec<Value> = Vec::new();
    let mut gone: Vec<String> = Vec::new();
    for round in 0..8_u64 {
        let mut doomed = Vec::new();
        for n in 0..20 {
            doomed.push(add(&server.base, &format!("d{round}-{n}"), "doomed door").await);
        }
        let names: Vec<_> = doomed.iter().map(String::as_str).collect();
        erasures.push(erase(&server.base, &names).await);
        gone.extend(doomed);
        // Killed ever later on the way to completion.
        let end = Instant::now() + Duration::from_millis(round * 60);
        while Instant::now() < end {
            let key = format!("k{}", kept.len());
            kept.push(add(&server.base, &key, "kept door").await);
        }
        drop(server);
        server = Server::start(dir.path());
        for id in &gone {
            assert_eq!(lookup(&server.base, TOKEN, id).await.status(), 404);
        }
    }
    for erased in &erasures {
        assert_eq!(finished(&server.base, erased).await["events"], 20);
    }
    let found = ask_until(&server.base, "doomed", |answer| answer["index"]["up_to_date"] == true);
    assert_eq!(ids(&found.await), Vec::<String>::new());
    for id in &kept {
        assert_eq!(lookup(&server.base, TOKEN, id).await.status(), 200);
    }
    assert!(server.terminate(Duration::from_secs(20)).unwrap().success());
}

#[tokio::test]
async fn v10a_14_15_16_refusals_tell_nothing_and_change_nothing() {
    let dir = tempdir().unwrap();
    {
        let store = Store::open(dir.path(), Options::default()).unwrap();
        let actor = Principal::parse("agent:other").unwrap();
        let grant = |action| Grant {
            principal: actor.clone(),
            scope: ScopePath::parse(SCOPE).unwrap(),
            action,
            expires_at: None,
            revoked: false,
        };
        let grants = [Action::Capture, Action::Lookup].map(grant);
        store.provision(Uuid::now_v7(), &actor, STRANGER, &grants).unwrap();
    }
    let server = Server::start(dir.path());
    let base = &server.base;
    let id = add(base, "1", "door").await;
    let send = |token, body: Value| async move { post(base, token, "events/erase", &body).await };
    let wanted = json!({"scope": SCOPE, "event_ids": [id]});
    let denied = assert_error(send(STRANGER, wanted.clone()).await, 403, "FORBIDDEN").await;
    assert_hidden(&[denied], std::slice::from_ref(&id));
    let elsewhere = json!({"scope": "org:demo/ws:unknown", "event_ids": [id]});
    assert_error(send(TOKEN, elsewhere).await, 403, "FORBIDDEN").await;
    assert_error(send("wrong", wanted.clone()).await, 401, "UNAUTHENTICATED").await;
    let many: Vec<_> = (0..10_001).map(|_| Uuid::now_v7()).collect();
    for wrong in [
        json!({"scope": SCOPE}),
        json!({"scope": SCOPE, "event_ids": []}),
        json!({"scope": SCOPE, "event_ids": ["door"]}),
        json!({"scope": SCOPE, "event_ids": [id], "reason": "x"}),
        json!({"scope": SCOPE, "event_ids": many}),
    ] {
        assert_eq!(send(TOKEN, wrong).await.status(), 400);
    }
    assert_eq!(lookup(base, TOKEN, &id).await.status(), 200);

    let unknown = Uuid::now_v7().to_string();
    let erased = erase(base, &[&id, &unknown, &id]).await;
    assert_eq!((&erased["erased"], &erased["not_found"]), (&json!(1), &json!([unknown])));
    let nothing = erase(base, &[&unknown]).await;
    assert_eq!(nothing, json!({"erasures": [], "erased": 0, "not_found": [unknown]}));
    let erasure_id = erased["erasures"][0].as_str().unwrap();
    for (token, id) in [(STRANGER, erasure_id), (TOKEN, unknown.as_str()), (TOKEN, "door")] {
        assert_error(erasure(base, token, id).await, 404, "NOT_FOUND").await;
    }
    finished(base, &erased).await;
}

#[tokio::test]
async fn v10a_19_an_erasure_that_fails_does_not_slow_down_the_others() {
    let dir = tempdir().unwrap();
    let server = Server::start(dir.path());
    let damaged = add(&server.base, "1", "door").await;
    let made = post(&server.base, TOKEN, "facts", &fact("door", "red", &[&damaged])).await;
    assert_eq!(made.status(), 201);
    assert!(server.terminate(Duration::from_secs(20)).unwrap().success());
    {
        let (options, path) = (rocksdb::Options::default(), dir.path().join("db"));
        let families = rocksdb::DB::list_cf(&options, &path).unwrap();
        let database = rocksdb::DB::open_cf(&options, &path, families).unwrap();
        let knowledge = database.cf_handle("knowledge").unwrap();
        let mut known = database.iterator_cf(knowledge, rocksdb::IteratorMode::Start);
        // The version of the fact.
        let (key, _) = known.find_map(|entry| entry.ok().filter(|(key, _)| key[0] == 19)).unwrap();
        database.put_cf(knowledge, key, b"\x01{").unwrap();
    }
    let server = Server::start(dir.path());
    let failing = erase(&server.base, &[&damaged]).await;
    // It has failed twice, and is tried again after 15 seconds.
    sleep(Duration::from_secs(6)).await;
    let started = Instant::now();
    let healthy = add(&server.base, "2", "door").await;
    let erased = erase(&server.base, &[&healthy]).await;
    finished(&server.base, &erased).await;
    // Together with the other one, it would wait for that.
    assert!(started.elapsed() < Duration::from_secs(6), "{:?}", started.elapsed());
    let id = failing["erasures"][0].as_str().unwrap();
    let state: Value = erasure(&server.base, TOKEN, id).await.json().await.unwrap();
    assert_eq!(state["status"], "purging");
}

#[tokio::test]
async fn v10a_19_an_index_folder_that_must_stay_holds_back_only_the_completion() {
    let dir = tempdir().unwrap();
    let server = Server::start(dir.path());
    let gone = add(&server.base, "1", "door q8Zr2Hf4").await;
    // So that the files stay until they are rewritten.
    add(&server.base, "2", "door").await;
    ask_until(&server.base, "door", |answer| ids(answer).len() == 2).await;
    // Of an index whose owner cannot be told.
    let stray = dir.path().join("index/text").join(Uuid::now_v7().simple().to_string());
    std::fs::create_dir(&stray).unwrap();
    std::fs::write(stray.join("text"), "q8Zr2Hf4").unwrap();
    let erased = erase(&server.base, &[&gone]).await;
    let only = [stray.join("text").display().to_string()];
    let deadline = Instant::now() + Duration::from_secs(20);
    while files_with(dir.path(), "q8Zr2Hf4") != only {
        assert!(Instant::now() < deadline, "other files still have it");
        sleep(Duration::from_millis(100)).await;
    }
    // It would complete at once.
    sleep(Duration::from_secs(1)).await;
    let id = erased["erasures"][0].as_str().unwrap();
    let state: Value = erasure(&server.base, TOKEN, id).await.json().await.unwrap();
    assert_eq!(state["status"], "purging");
    std::fs::remove_dir_all(&stray).unwrap();
    finished(&server.base, &erased).await;
}

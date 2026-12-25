//! Recall and indexing over HTTP.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod support;

use std::sync::Arc;
use std::time::Duration;

use anvay_core::{Action, Grant, Principal, ScopePath};
use anvay_index::{Progress, TextIndex};
use anvay_storage::{Options, Store};
use reqwest::Client;
use serde_json::{Value, json};
use support::{
    ACTOR, SCOPE, Server, TOKEN, assert_error, assert_hidden, body, capture, event_id, index,
    lookup, serve,
};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep};
use uuid::Uuid;

const LAYERS: [&str; 5] = ["events", "episodes", "facts", "beliefs", "understanding"];

async fn post(base: &str, token: &str, body: &Value) -> reqwest::Response {
    let request = Client::new().post(format!("{base}/v1/recall")).bearer_auth(token);
    request.json(body).send().await.unwrap()
}

async fn recall(base: &str, query: &str) -> Vec<Value> {
    let response = post(base, TOKEN, &json!({ "scope": SCOPE, "query": query })).await;
    assert_eq!(response.status(), 200);
    let found: Value = response.json().await.unwrap();
    found["layers"]["events"].as_array().unwrap().clone()
}

async fn status(base: &str, id: &str) -> String {
    let url = format!("{base}/v1/events/{id}/status");
    let response = Client::new().get(url).bearer_auth(TOKEN).send().await.unwrap();
    assert_eq!(response.status(), 200);
    response.json::<Value>().await.unwrap()["status"].as_str().unwrap().to_owned()
}

/// Polls until the event is `indexed`. At that moment recall must return it.
async fn wait_indexed(base: &str, id: &str, query: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut seen = Vec::new();
    loop {
        let now = status(base, id).await;
        if now == "indexed" {
            let found = recall(base, query).await;
            assert!(found.iter().any(|item| item["id"] == id), "{found:?}");
            return;
        }
        assert!(["captured", "processing", "processed"].contains(&now.as_str()), "{now}");
        seen.push(now);
        assert!(Instant::now() < deadline, "never indexed: {seen:?}");
        sleep(Duration::from_millis(5)).await;
    }
}

fn json_body(key: &str, data: &Value) -> Value {
    let mut sent = body(key, "");
    sent["content"] = json!({ "kind": "json", "data": data });
    sent
}

#[tokio::test]
async fn v03b_01_05_06_and_v09a_04_captured_events_become_one_result_each() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let base = &server.base;
    let text = body("text", "Rejected atlas.example because it is a directory listing.");
    let first = event_id(capture(base, TOKEN, &text).await).await;
    wait_indexed(base, &first, "directory listing").await;
    let data = json!({ "reason": "Wrong region", "company": "Atlas", "tags": ["a", "b"] });
    let second = event_id(capture(base, TOKEN, &json_body("json", &data)).await).await;
    wait_indexed(base, &second, "wrong region").await;

    let found = recall(base, "directory listing").await;
    assert_eq!(found.len(), 1);
    let recorded_at = found[0]["recorded_at"].clone();
    let expected = json!({
        "id": first,
        "text": "Rejected atlas.example because it is a directory listing.",
        "truncated": false,
        "scope": SCOPE,
        "actor": ACTOR,
        "modality": "feedback",
        "context": { "observed_at": "2026-12-23T06:00:00Z", "labels": ["review"] },
        "recorded_at": recorded_at,
    });
    assert_eq!(found[0], expected);
    let looked_up: Value = lookup(base, TOKEN, &first).await.json().await.unwrap();
    assert_eq!(looked_up["recorded_at"], recorded_at);

    let found = recall(base, "region").await;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0]["id"], second);
    assert_eq!(found[0]["text"], "company: Atlas; reason: Wrong region; tags: (a, b)");

    // A retry of an indexed event adds nothing.
    assert_eq!(event_id(capture(base, TOKEN, &text).await).await, first);
    sleep(Duration::from_millis(1_200)).await; // Two rounds of the indexer.
    assert_eq!(recall(base, "directory listing").await.len(), 1);
    assert_eq!(status(base, &first).await, "indexed");
}

#[tokio::test]
async fn v03b_02_concurrent_retries_give_one_result() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let mut requests = JoinSet::new();
    for _ in 0..32 {
        let base = server.base.clone();
        requests.spawn(async move {
            event_id(capture(&base, TOKEN, &body("same", "one directory")).await).await
        });
    }
    let mut ids = requests.join_all().await;
    ids.dedup();
    assert_eq!(ids.len(), 1);
    wait_indexed(&server.base, &ids[0], "directory").await;
    assert_eq!(recall(&server.base, "directory").await.len(), 1);
}

#[tokio::test]
async fn v03b_03_events_not_yet_indexed_at_a_crash_are_indexed_after_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut captured: Vec<String> = Vec::new();
    for round in 0..5 {
        let server = Server::start(dir.path());
        for (n, id) in captured.iter().enumerate() {
            wait_indexed(&server.base, id, &format!("word{n}")).await;
            assert_eq!(recall(&server.base, &format!("word{n}")).await.len(), 1);
        }
        let sent = body(&format!("k{round}"), &format!("word{round}"));
        captured.push(event_id(capture(&server.base, TOKEN, &sent).await).await);
        // Within the indexer's pause, so the change is still waiting.
        drop(server);
    }
}

#[tokio::test]
async fn v03b_04_an_index_commit_that_no_reader_saw_is_used_after_a_crash() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let id = event_id(capture(&server.base, TOKEN, &body("k", "a directory")).await).await;
    drop(server);
    // The disk now looks as it does after a crash that follows the commit.
    let store = Arc::new(Store::open(dir.path(), Options::default()).unwrap());
    let committed = TextIndex::open(Arc::clone(&store), dir.path());
    while committed.step().unwrap() != Progress::Idle {}
    drop(committed);
    drop(store);
    let server = Server::start(dir.path());
    let found = recall(&server.base, "directory").await;
    assert_eq!((found.len(), &found[0]["id"]), (1, &json!(id)));
    wait_indexed(&server.base, &id, "directory").await;
    assert_eq!(recall(&server.base, "directory").await.len(), 1);
}

#[tokio::test]
async fn v09a_02_layers_without_data_are_empty_and_unknown_ones_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let id = event_id(capture(&server.base, TOKEN, &body("k", "alpha")).await).await;
    wait_indexed(&server.base, &id, "alpha").await;
    let ask = async |include: Value| {
        let sent = json!({ "scope": SCOPE, "query": "alpha", "include": include });
        post(&server.base, TOKEN, &sent).await
    };
    let subsets = [&LAYERS[..], &[], &["facts"], &["facts", "events"], &["events", "events"]];
    for include in subsets {
        let response = ask(json!(include)).await;
        assert_eq!(response.status(), 200);
        let found: Value = response.json().await.unwrap();
        assert_eq!(found["index"], json!({ "up_to_date": true }));
        let layers = found["layers"].as_object().unwrap();
        for name in LAYERS {
            let expected = include.contains(&name).then(|| usize::from(name == "events"));
            let count = layers.get(name).map(|items| items.as_array().unwrap().len());
            assert_eq!(count, expected, "{name} of {include:?}");
        }
    }
    for include in [json!(["events", "secrets"]), json!("events"), json!(null), json!([1])] {
        let error = assert_error(ask(include).await, 400, "INVALID_REQUEST").await;
        assert_hidden(&[error], &["secrets".into()]);
    }
}

#[tokio::test]
async fn v09a_03_limits_outside_the_range_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let mut last = String::new();
    for n in 0..60 {
        let sent = body(&format!("k{n}"), &format!("alpha {n}"));
        last = event_id(capture(&server.base, TOKEN, &sent).await).await;
    }
    wait_indexed(&server.base, &last, "alpha 59").await;
    let ask = async |budgets: Value| {
        let sent = json!({ "scope": SCOPE, "query": "alpha", "budgets": budgets });
        post(&server.base, TOKEN, &sent).await
    };
    let layer = |limit: Value| json!({ "per_layer_limits": { "events": limit } });
    let accepted = [
        (json!({}), 10),
        (layer(json!(0)), 0),
        (layer(json!(50)), 50),
        (json!({ "per_layer_limits": { "facts": 2 }, "max_text_bytes": 0 }), 10),
    ];
    for (budgets, expected) in accepted {
        let found: Value = ask(budgets.clone()).await.json().await.unwrap();
        assert_eq!(found["layers"]["events"].as_array().unwrap().len(), expected, "{budgets}");
    }
    for limit in [json!(51), json!(-1), json!(1.5), json!("3"), json!(null), json!([3])] {
        assert_error(ask(layer(limit)).await, 400, "INVALID_REQUEST").await;
    }
    for refused in [
        json!([]),
        json!({ "per_layer_limits": { "secrets": 1 } }),
        json!({ "max_text_bytes": 256 * 1024 + 1 }),
        json!({ "tokens": 5 }),
    ] {
        assert_error(ask(refused).await, 400, "INVALID_REQUEST").await;
    }
}

#[tokio::test]
async fn v09a_03_queries_outside_the_range_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let first = event_id(capture(&server.base, TOKEN, &body("k", "alpha")).await).await;
    wait_indexed(&server.base, &first, "alpha").await;
    let query = |query: String| json!({ "scope": SCOPE, "query": query });
    for refused in [query(String::new()), query(" ".into()), query("a".repeat(16 * 1024 + 1))] {
        assert_error(post(&server.base, TOKEN, &refused).await, 400, "INVALID_REQUEST").await;
    }
    assert_eq!(post(&server.base, TOKEN, &query("ह".repeat(4_000))).await.status(), 200);
    let large = post(&server.base, TOKEN, &query("a".repeat(70_000))).await;
    assert_error(large, 413, "PAYLOAD_TOO_LARGE").await;
}

#[tokio::test]
async fn v09a_05_every_refusal_is_the_same_and_reveals_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path(), Options::default()).unwrap());
    let actor = Principal::parse(ACTOR).unwrap();
    let mut tokens = Vec::new();
    for actions in [&[Action::Capture, Action::Recall][..], &[Action::Capture, Action::Lookup]] {
        let grants: Vec<Grant> = actions
            .iter()
            .map(|action| Grant {
                principal: actor.clone(),
                scope: ScopePath::parse(SCOPE).unwrap(),
                action: *action,
                expires_at: None,
                revoked: false,
            })
            .collect();
        let token = format!("token-{}", tokens.len());
        store.provision(Uuid::now_v7(), &actor, &token, &grants).unwrap();
        tokens.push(token);
    }
    let base = serve(Arc::clone(&store)).await;
    let mut sent = body("k", "secret alpha");
    for token in &tokens {
        event_id(capture(&base, token, &sent).await).await;
    }
    let ask = async |token: &str, scope: &str| {
        let sent = json!({ "scope": scope, "query": "alpha" });
        assert_error(post(&base, token, &sent).await, 403, "FORBIDDEN").await
    };
    let unknown = ask(&tokens[0], "org:none").await;
    // Without a recall grant, although the caller may capture and look up here.
    let mut errors = vec![ask(&tokens[1], SCOPE).await];
    let parent = SCOPE.rsplit_once('/').unwrap().0;
    let child = format!("{SCOPE}/user:a");
    for scope in [parent, child.as_str(), "org:demo", &format!("{SCOPE}2"), "org:Demo"] {
        errors.push(ask(&tokens[0], scope).await);
    }
    assert!(errors.iter().all(|error| *error == unknown), "{errors:?}");
    assert_hidden(&errors, &["secret".into(), "alpha".into(), SCOPE.into(), "org:".into()]);
    sent = json!({ "scope": SCOPE, "query": "alpha" });
    let stranger = post(&base, "no-such-token", &sent).await;
    assert_hidden(&[assert_error(stranger, 401, "UNAUTHENTICATED").await], &["alpha".into()]);
}

#[tokio::test]
async fn v05a_05_recall_without_an_index_is_an_error_and_the_rest_works() {
    let dir = tempfile::tempdir().unwrap();
    drop(Server::start(dir.path()));
    let store = Arc::new(Store::open(dir.path(), Options::default()).unwrap());
    // Nothing builds an index here, as during a long rebuild.
    std::fs::remove_dir_all(dir.path().join("index")).ok();
    assert_eq!(index(&store).position(Uuid::nil()), None);
    let base = serve(store).await;
    let id = event_id(capture(&base, TOKEN, &body("k", "alpha")).await).await;
    let sent = json!({ "scope": SCOPE, "query": "alpha" });
    assert_error(post(&base, TOKEN, &sent).await, 503, "INDEX_REBUILDING").await;
    assert_eq!(lookup(&base, TOKEN, &id).await.status(), 200);
    assert_eq!(status(&base, &id).await, "captured");
}

/// Lets the server write to its index folders, or not.
fn set_writable(dir: &std::path::Path, writable: bool) {
    use std::os::unix::fs::PermissionsExt;
    let mode = if writable { 0o755 } else { 0o555 };
    let mut folders = vec![dir.join("index/text")];
    while let Some(folder) = folders.pop() {
        // Before looking inside, which needs no permission to write.
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).unwrap();
        let entries = std::fs::read_dir(&folder).unwrap().map(|entry| entry.unwrap().path());
        folders.extend(entries.filter(|path| path.is_dir()));
    }
}

#[tokio::test]
async fn v05a_10_an_index_that_cannot_be_written_stops_only_indexing() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let base = &server.base;
    let old = event_id(capture(base, TOKEN, &body("old", "alpha")).await).await;
    wait_indexed(base, &old, "alpha").await;
    set_writable(dir.path(), false);
    let new = event_id(capture(base, TOKEN, &body("new", "alpha")).await).await;
    sleep(Duration::from_secs(2)).await;
    // Recall still answers, and says that it does not cover everything.
    let sent = json!({ "scope": SCOPE, "query": "alpha" });
    let found: Value = post(base, TOKEN, &sent).await.json().await.unwrap();
    assert_eq!(found["index"], json!({ "up_to_date": false }));
    assert_eq!(found["layers"]["events"].as_array().unwrap().len(), 1);
    assert_eq!(status(base, &new).await, "processed");
    set_writable(dir.path(), true);
    wait_indexed(base, &new, "alpha").await;
    assert_eq!(recall(base, "alpha").await.len(), 2);
    drop(server);

    // The same without any index to fall back on.
    std::fs::remove_file(dir.path().join("index/text/LIVE")).unwrap();
    set_writable(dir.path(), false);
    let server = Server::start(dir.path());
    let base = &server.base;
    let last = event_id(capture(base, TOKEN, &body("last", "alpha")).await).await;
    assert_error(post(base, TOKEN, &sent).await, 503, "INDEX_REBUILDING").await;
    set_writable(dir.path(), true);
    wait_indexed(base, &last, "alpha").await;
    assert_eq!(recall(base, "alpha").await.len(), 3);
}

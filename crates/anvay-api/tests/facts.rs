//! Facts over HTTP, against real server processes.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anvay_core::{Action, Grant, Principal, ScopePath, Timestamp};
use anvay_index::{Progress, TextIndex};
use anvay_storage::{Options, Store};
use reqwest::{Client, Response};
use serde_json::{Value, json};
use support::{
    ACTOR, SCOPE, Server, TOKEN, assert_error, assert_hidden, assert_stored, body, capture,
    event_id, serve,
};
use tokio::time::{Instant, sleep};
use uuid::Uuid;

async fn post(base: &str, path: &str, body: &Value) -> Response {
    let request = Client::new().post(format!("{base}/v1/{path}")).bearer_auth(TOKEN);
    request.json(body).send().await.unwrap()
}

fn budget(more: &Value) -> Value {
    let mut body = json!({"scope": SCOPE, "subject": "campaign atlas", "predicate": "budget"});
    body.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    body
}

fn recorded(value: &Value) -> Value {
    budget(
        &json!({"value": value, "verified": true, "valid": {"from": "2026-01-01T00:00:00+05:30"}}),
    )
}

fn corrected(value: &Value, based_on: u64) -> Value {
    let valid = json!({"from": "2026-02-01T00:00:00Z"});
    budget(&json!({"value": value, "valid": valid, "based_on": based_on}))
}

async fn made(response: Response) -> Value {
    assert_eq!(response.status(), 201);
    response.json().await.unwrap()
}

async fn values(base: &str, times: &Value) -> Vec<Value> {
    let response = post(base, "facts/ask", &budget(times)).await;
    assert_eq!(response.status(), 200);
    let answer: Value = response.json().await.unwrap();
    let claims = answer["claims"].as_array().unwrap();
    let versions = claims.iter().flat_map(|claim| claim["versions"].as_array().unwrap());
    versions.map(|version| version["value"].clone()).collect()
}

/// Recalls until the index has caught up.
async fn recalled(base: &str, query: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let response = post(base, "recall", &json!({"scope": SCOPE, "query": query})).await;
        if response.status() == 200 {
            let answer: Value = response.json().await.unwrap();
            if answer["index"]["up_to_date"] == true {
                return answer["layers"].clone();
            }
        }
        assert!(Instant::now() < deadline);
        sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn v07_01_02_03_04_what_was_known_before_and_after_a_correction() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let base = &server.base;
    let first = made(post(base, "facts", &recorded(&json!(500_000))).await).await;
    let second = post(base, "facts/correct", &corrected(&json!(800_000), 1)).await;
    let second = made(second).await;
    assert_eq!((&first["revision"], &second["revision"]), (&json!(1), &json!(2)));
    let (before, after) = (&first["recorded_at"], &second["recorded_at"]);
    let day = |day| format!("2026-{day}T12:00:00Z");
    for (valid, known, expected) in [
        (day("02-05"), before, 500_000),
        (day("02-05"), after, 800_000),
        (day("01-20"), after, 500_000),
    ] {
        let times = json!({"valid_at": valid, "known_at": known});
        assert_eq!(values(base, &times).await, [json!(expected)]);
    }
    // The offset of the first start was half a day before its date in UTC.
    let edge = |time| json!({"valid_at": time});
    assert_eq!(values(base, &edge("2025-12-31T18:29:59.999999Z")).await, Vec::<Value>::new());
    assert_eq!(values(base, &edge("2025-12-31T18:30:00Z")).await, [json!(500_000)]);
    assert_eq!(values(base, &edge("2026-01-31T23:59:59.999999Z")).await, [json!(500_000)]);
    assert_eq!(values(base, &edge("2026-02-01T00:00:00Z")).await, [json!(800_000)]);
    // And of recorded time, at a moment whose value the correction changed.
    for (change, past, now) in [
        (before, vec![], vec![json!(500_000)]),
        (after, vec![json!(500_000)], vec![json!(800_000)]),
    ] {
        let change = Timestamp::parse_rfc3339(change.as_str().unwrap()).unwrap().as_micros();
        for (micros, expected) in [(change - 1, &past), (change, &now), (change + 1, &now)] {
            let known = Timestamp::from_micros(micros).to_rfc3339().unwrap();
            let times = json!({"valid_at": day("02-05"), "known_at": known});
            assert_eq!(values(base, &times).await, *expected, "{known}");
        }
    }
}

#[tokio::test]
async fn v07_07_12_conflicts_name_the_present_revision() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let base = &server.base;
    let mut first = recorded(&json!("five"));
    first["idempotency_key"] = json!("k");
    let one = made(post(base, "facts", &first).await).await;
    let again = made(post(base, "facts", &first).await).await;
    assert_eq!((&one["replayed"], &again["replayed"]), (&json!(false), &json!(true)));
    assert_eq!(one["recorded_at"], again["recorded_at"]);
    first["value"] = json!("six");
    assert_error(post(base, "facts", &first).await, 409, "PAYLOAD_MISMATCH").await;
    let conflict = post(base, "facts", &recorded(&json!("six"))).await;
    let conflict = assert_error(conflict, 409, "FACT_CONFLICT").await;
    let stale = post(base, "facts/correct", &corrected(&json!("six"), 7)).await;
    let stale = assert_error(stale, 409, "FACT_CHANGED").await;
    assert_eq!([&conflict["details"], &stale["details"]], [&json!({"revision": 1}); 2]);
    assert!(!conflict.to_string().contains("atlas"));
    drop(server);
    let server = Server::start(dir.path());
    first["value"] = json!("five");
    let later = made(post(&server.base, "facts", &first).await).await;
    assert_eq!(later, again);
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // Mostly a list of requests.
async fn v07_16_invalid_requests_store_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let base = &server.base;
    let day = "2026-01-01T00:00:00Z";
    for (field, value) in [
        ("valid", json!({"from": day, "to": day})),
        ("valid", json!({"from": day, "to": "2025-01-01T00:00:00Z"})),
        ("valid", json!({"from": "2026-01-01"})),
        ("valid", json!({"from": day, "to": null})),
        ("valid", json!([day])),
        ("value", json!(null)),
        ("value", json!({"a": 1})),
        ("value", json!("x".repeat(4_097))),
        ("subject", json!(" ")),
        ("predicate", json!("x".repeat(257))),
        ("qualifiers", json!({"a": 1})),
        ("cardinality", json!("some")),
        ("sources", json!(["7d9f3c52-0000-7000-8000-000000000000"])),
        ("reason", json!("")),
        ("idempotency_key", json!("")),
        ("unknown", json!(1)),
        ("valid", json!({"from": "10000-01-01T00:00:00Z"})),
        ("valid", json!({"from": day, "to": "9999-12-31T23:59:60Z"})),
        ("value", json!("a\u{0}")),
    ] {
        let mut body = recorded(&json!(1));
        body[field] = value.clone();
        assert_error(post(base, "facts", &body).await, 400, "INVALID_REQUEST").await;
        // Null withdraws, and a correction has no cardinality.
        if value.is_null() {
            continue;
        }
        let mut body = corrected(&json!(1), 1);
        body[field] = value;
        assert_error(post(base, "facts/correct", &body).await, 400, "INVALID_REQUEST").await;
    }
    for (field, value) in [
        ("subject", json!("campaign atlas ")),
        ("subject", json!("")),
        ("predicate", json!("a\nb")),
        ("qualifiers", json!({"a": " b"})),
        ("qualifiers", (0..9).map(|n| (n.to_string(), json!("a"))).collect()),
    ] {
        let mut body = json!({"scope": SCOPE, "subject": "campaign atlas"});
        body[field] = value;
        assert_error(post(base, "facts/ask", &body).await, 400, "INVALID_REQUEST").await;
    }
    let never = corrected(&json!(1), 0);
    assert_error(post(base, "facts/correct", &never).await, 400, "INVALID_REQUEST").await;
    // Leaving out the value is not a withdrawal.
    let mut withdrawal = corrected(&json!(null), 1);
    withdrawal.as_object_mut().unwrap().remove("value");
    assert_error(post(base, "facts/correct", &withdrawal).await, 400, "INVALID_REQUEST").await;
    let repeated = budget(&json!({"value": 1, "valid": {"from": day}})).to_string();
    let repeated = repeated.replacen('{', r#"{"qualifiers":{"a":"1","a":"2"},"#, 1);
    let request = Client::new().post(format!("{base}/v1/facts")).bearer_auth(TOKEN);
    let request = request.header("Content-Type", "application/json").body(repeated);
    assert_error(request.send().await.unwrap(), 400, "INVALID_REQUEST").await;
    assert_stored(server, dir.path(), 0);
}

#[tokio::test]
async fn v07_17_recall_returns_the_corrected_fact_beside_its_event() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let base = &server.base;
    let note = capture(base, TOKEN, &body("n", "atlas budget minutes")).await;
    let source = event_id(note).await;
    let mut first = recorded(&json!("green"));
    first["sources"] = json!([source]);
    let claim = made(post(base, "facts", &first).await).await["claim_id"].clone();
    let layers = recalled(base, "atlas green").await;
    assert_eq!(layers["events"][0]["id"], json!(source));
    let fact = &layers["facts"][0];
    assert_eq!((&fact["id"], &fact["sources"]), (&claim, &json!([source])));
    assert_eq!(fact["text"], "campaign atlas, budget: green");
    assert_eq!(fact["verified"], true);
    assert!(fact["context"]["observed_at"].is_string());

    made(post(base, "facts/correct", &corrected(&json!("blue"), 1)).await).await;
    let layers = recalled(base, "atlas green").await;
    // Its earlier span still has the old value, but that is not valid now.
    let now: Vec<_> = layers["facts"].as_array().unwrap().iter().map(|f| &f["value"]).collect();
    assert_eq!(now, [&json!("blue")]);
    // Once it holds at no time, its words find nothing.
    let mut whole = corrected(&json!("red"), 2);
    whole["valid"] = json!({"from": "2025-01-01T00:00:00Z"});
    made(post(base, "facts/correct", &whole).await).await;
    for (query, found) in [("green", 0), ("blue", 0), ("red", 1)] {
        assert_eq!(recalled(base, query).await["facts"].as_array().unwrap().len(), found);
    }
    drop(server);
    let store = Arc::new(Store::open(dir.path(), Options::default()).unwrap());
    let live = support::index(&store);
    while live.step().unwrap() != Progress::Idle {}
    let fresh = tempfile::tempdir().unwrap();
    let rebuilt = TextIndex::open(store, fresh.path());
    assert_eq!(rebuilt.step().unwrap(), Progress::Rebuilt);
    assert_eq!(live.entries().unwrap(), rebuilt.entries().unwrap());
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // Mostly a list of requests.
async fn v07_15_without_permission_the_answer_is_always_the_same() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), Options::default()).unwrap();
    let actor = Principal::parse(ACTOR).unwrap();
    let all = [Action::Recall, Action::Assert, Action::Decide];
    let grants = |scope: &str, actions: &[Action]| -> Vec<Grant> {
        let grant = |action: &Action| Grant {
            principal: actor.clone(),
            scope: ScopePath::parse(scope).unwrap(),
            action: *action,
            expires_at: None,
            revoked: false,
        };
        actions.iter().map(grant).collect()
    };
    // One may do all, one only elsewhere, and one nothing. The names are the same.
    let others = [format!("{}1", &TOKEN[1..]), format!("{}2", &TOKEN[1..])];
    let elsewhere = grants("org:demo", &all);
    for (token, grants) in
        [(TOKEN, grants(SCOPE, &all)), (&others[0], elsewhere), (&others[1], vec![])]
    {
        store.provision(Uuid::now_v7(), &actor, token, &grants).unwrap();
    }
    let base = &serve(store).await;
    let claim = made(post(base, "facts", &recorded(&json!("secret"))).await).await;
    let mut errors = Vec::new();
    for token in &others {
        for subject in ["campaign atlas", "unknown"] {
            for (path, mut body) in [
                ("facts/ask", budget(&json!({}))),
                ("facts", recorded(&json!(1))),
                ("facts", budget(&json!({"value": 1, "valid": {"from": "2026-01-01T00:00:00Z"}}))),
                ("facts/correct", corrected(&json!(1), 1)),
                ("facts/correct", corrected(&json!(null), 9)),
            ] {
                body["subject"] = json!(subject);
                let request = Client::new().post(format!("{base}/v1/{path}")).bearer_auth(token);
                let response = request.json(&body).send().await.unwrap();
                errors.push(assert_error(response, 403, "FORBIDDEN").await);
            }
        }
    }
    assert!(errors.iter().all(|error| *error == errors[0]), "{errors:?}");
    assert_hidden(&errors, &["secret".into(), "atlas".into()]);
    assert_eq!(values(base, &json!({})).await, [json!("secret")]);
    let answer: Value = post(base, "facts/ask", &budget(&json!({}))).await.json().await.unwrap();
    assert_eq!(answer["claims"][0]["revision"], claim["revision"]);
}

#[tokio::test]
async fn the_largest_claim_fits_in_a_reply() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let base = &server.base;
    // Each quote takes two bytes in a reply.
    let value = |number: usize| format!("{number:04}{}", "\"".repeat(4_092));
    let sending = at_once(8, 250, |number| {
        let mut body = recorded(&json!(value(number)));
        body["reason"] = json!("\"".repeat(1_024));
        body["verified"] = json!(number < 200);
        body["cardinality"] = json!("many");
        let base = base.clone();
        async move { assert_eq!(post(&base, "facts", &body).await.status(), 201) }
    });
    sending.await;
    let response = post(base, "facts/ask", &budget(&json!({}))).await;
    let bytes = response.bytes().await.unwrap();
    let answer: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(answer["claims"][0]["versions"].as_array().unwrap().len(), 250);
    assert!(bytes.len() > 2_500_000);
    let mut more = recorded(&json!("one more"));
    more["cardinality"] = json!("many");
    assert_error(post(base, "facts", &more).await, 400, "INVALID_REQUEST").await;
}

/// Runs the work for each number, some at the same time.
async fn at_once<F: Future<Output = ()> + Send + 'static>(
    most: usize, count: usize, work: impl Fn(usize) -> F,
) {
    let mut tasks = tokio::task::JoinSet::new();
    for number in 0..count {
        if tasks.len() == most {
            tasks.join_next().await.unwrap().unwrap();
        }
        tasks.spawn(work(number));
    }
    while let Some(done) = tasks.join_next().await {
        done.unwrap();
    }
}

async fn until(made: &AtomicBool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !made.load(Ordering::Relaxed) {
        assert!(Instant::now() < deadline);
        sleep(Duration::from_millis(1)).await;
    }
}

#[tokio::test]
async fn v07_13_a_kill_during_corrections_loses_no_confirmed_one() {
    let dir = tempfile::tempdir().unwrap();
    let mut confirmed = 0;
    for round in 0..6 {
        let server = Server::start(dir.path());
        let base = server.base.clone();
        let revision = post(&base, "facts/ask", &budget(&json!({}))).await;
        let revision: Value = revision.json().await.unwrap();
        let mut revision = revision["claims"][0]["revision"].as_u64().unwrap_or(0);
        // One more may have been stored without an answer.
        assert!(revision == confirmed || revision == confirmed + 1);
        if revision > 0 {
            assert_eq!(values(&base, &json!({})).await, [json!(revision)]);
        }
        let made = Arc::new(AtomicBool::new(false));
        let first = Arc::clone(&made);
        let sending = tokio::spawn(async move {
            loop {
                let next = json!(revision + 1);
                let response = if revision == 0 {
                    let first = recorded(&next);
                    Client::new().post(format!("{base}/v1/facts")).json(&first)
                } else {
                    let next = corrected(&next, revision);
                    Client::new().post(format!("{base}/v1/facts/correct")).json(&next)
                };
                match response.bearer_auth(TOKEN).send().await {
                    Ok(response) if response.status() == 201 => {
                        revision += 1;
                        first.store(true, Ordering::Relaxed);
                    }
                    _ => return revision,
                }
            }
        });
        until(&made).await;
        sleep(Duration::from_millis(37 * round)).await;
        drop(server);
        let last = sending.await.unwrap();
        assert!(last > confirmed);
        confirmed = last;
    }
}

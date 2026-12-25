//! Facts over HTTP, against real server processes.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod support;

use std::time::Duration;

use reqwest::{Client, Response};
use serde_json::{Value, json};
use support::{SCOPE, Server, TOKEN, assert_error, body, capture, event_id};
use tokio::time::{Instant, sleep};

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
async fn v07_01_to_04_what_was_known_before_and_after_a_correction() {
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
}

#[tokio::test]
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
    ] {
        let mut body = recorded(&json!(1));
        body[field] = value;
        assert_error(post(base, "facts", &body).await, 400, "INVALID_REQUEST").await;
    }
    // Leaving out the value is not a withdrawal.
    let mut withdrawal = corrected(&json!(null), 1);
    withdrawal.as_object_mut().unwrap().remove("value");
    assert_error(post(base, "facts/correct", &withdrawal).await, 400, "INVALID_REQUEST").await;
    let repeated = budget(&json!({"value": 1, "valid": {"from": day}})).to_string();
    let repeated = repeated.replacen('{', r#"{"qualifiers":{"a":"1","a":"2"},"#, 1);
    let request = Client::new().post(format!("{base}/v1/facts")).bearer_auth(TOKEN);
    let request = request.header("Content-Type", "application/json").body(repeated);
    assert_error(request.send().await.unwrap(), 400, "INVALID_REQUEST").await;
    assert_eq!(values(base, &json!({})).await, Vec::<Value>::new());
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
    made(post(base, "facts/correct", &corrected(&json!(null), 2)).await).await;
    assert_eq!(recalled(base, "atlas green").await["facts"], json!([]));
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
                    Ok(response) if response.status() == 201 => revision += 1,
                    _ => return revision,
                }
            }
        });
        sleep(Duration::from_millis(150 + 37 * round)).await;
        drop(server);
        let last = sending.await.unwrap();
        assert!(last > confirmed);
        confirmed = last;
    }
}

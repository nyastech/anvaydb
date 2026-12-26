//! V08a over HTTP, against real server processes.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod support;

use std::time::Duration;

use reqwest::{Client, Response};
use serde_json::{Value, json};
use support::{
    PERSON_TOKEN, SCOPE, Server, TOKEN, assert_error, assert_hidden, body, capture, lookup,
    server_with_person,
};
use tokio::time::{Instant, sleep};
use uuid::Uuid;

async fn post(base: &str, token: &str, path: &str, body: &Value) -> Response {
    let request = Client::new().post(format!("{base}/v1/{path}")).bearer_auth(token);
    request.json(body).send().await.unwrap()
}

async fn belief(base: &str, token: &str, id: &str) -> Response {
    let request = Client::new().get(format!("{base}/v1/beliefs/{id}")).bearer_auth(token);
    request.send().await.unwrap()
}

fn review(reviewer: &str, more: &Value) -> Value {
    let mut review = json!({ "subject": "Company  directories", "decision": "reject",
        "reviewer": reviewer, "campaign": { "country": "US" }, "reason": "They only resell." });
    review.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    let mut sent = body("", "");
    sent.as_object_mut().unwrap().remove("idempotency_key");
    sent["content"] = json!({ "kind": "json", "data": { "review": review } });
    sent["context"]["labels"] = json!(["run:7"]);
    sent
}

async fn send(base: &str, body: &Value) -> Value {
    let response = capture(base, TOKEN, body).await;
    assert_eq!(response.status(), 202);
    response.json().await.unwrap()
}

/// Recalls until the index has caught up.
async fn recalled(base: &str, body: &Value) -> Value {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let response = post(base, TOKEN, "recall", body).await;
        if response.status() == 200 {
            let answer: Value = response.json().await.unwrap();
            if answer["index"]["up_to_date"] == true {
                return answer;
            }
        }
        assert!(Instant::now() < deadline);
        sleep(Duration::from_millis(20)).await;
    }
}

fn promotion(belief_id: &str) -> Value {
    json!({
        "belief_id": belief_id, "decision": "reject", "target": "org:demo",
        "subject": "list vendors", "predicate": "allowed", "value": false,
        "valid": { "from": "2026-01-01T00:00:00Z" }, "reason": "They do not reach buyers.",
        "idempotency_key": "p",
    })
}

#[tokio::test]
async fn v08a_01_05_17_a_review_is_returned_as_a_belief_and_in_its_episode() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let base = &server.base;
    let first = send(base, &review("user:asha", &json!({}))).await;
    let copy = send(base, &review("user:asha", &json!({ "subject": "company directories" }))).await;
    assert_eq!(first["review"], copy["review"]);
    assert_eq!(first["review"]["counts"], true);
    let id = first["review"]["belief_id"].as_str().unwrap();
    let ask =
        |campaign: Value| json!({ "scope": SCOPE, "query": "directories", "campaign": campaign });
    let found = recalled(base, &ask(json!({ "Country": "us", "size": "small" }))).await;
    let layers = &found["layers"];
    assert_eq!(layers["beliefs"].as_array().unwrap().len(), 1);
    let one = &layers["beliefs"][0];
    let expected = json!({
        "id": id, "subject": "company directories", "campaign": { "country": "us" },
        "text": "company directories: rejected, 0 for and 1 against (country: us)",
        "decision": "reject", "approvals": 0, "rejections": 1, "more_reviews": false, "score": 2.0 / 3.0,
        "approved_by": [], "rejected_by": [copy["event_id"], first["event_id"]],
    });
    assert_eq!(*one, expected);
    let episode = &layers["episodes"][0];
    assert_eq!((&episode["id"], &episode["event_count"]), (&json!("run:7"), &json!(2)));
    assert!(episode["text"].as_str().unwrap().contains("They only resell."));
    assert_eq!((&found["other_campaigns"], &found["more_beliefs"]), (&json!(false), &json!(false)));
    let found = recalled(base, &json!({ "scope": SCOPE, "query": "directories" })).await;
    assert_eq!(
        (&found["layers"]["beliefs"], &found["other_campaigns"]),
        (&json!([]), &json!(true))
    );
    let whole: Value = belief(base, TOKEN, id).await.json().await.unwrap();
    assert_eq!((&whole["scope"], &whole["rejections"]), (&json!(SCOPE), &json!(1)));
    assert_eq!(whole["reviews"][0]["captured_by"], "agent:prospector");
    assert_eq!(whole["reviews"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn v08a_10_a_review_that_cannot_count_is_stored_and_the_reply_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let base = &server.base;
    for (changes, word) in [
        (json!({ "reviewer": null }), "reviewer"),
        (json!({ "decision": "maybe" }), "a decision"),
        (json!({ "campain": {} }), "known fields"),
        (json!({ "subject": " " }), "subject"),
    ] {
        let sent = send(base, &review("user:asha", &changes)).await;
        assert_eq!(sent["review"]["counts"], false);
        let reason = sent["review"]["reason"].as_str().unwrap();
        assert!(reason.contains(word), "{changes}: {reason}");
        assert_eq!(lookup(base, TOKEN, sent["event_id"].as_str().unwrap()).await.status(), 200);
    }
    assert_eq!(send(base, &body("plain", "They only resell.")).await["review"], Value::Null);
    let found = recalled(base, &json!({ "scope": SCOPE, "query": "directories resell" })).await;
    assert_eq!(found["layers"]["beliefs"], json!([]));
    assert_eq!(found["layers"]["events"].as_array().unwrap().len(), 5);
    let campaigns =
        [json!({ "a": "" }), json!({ "a": "1", "A": "2" }), json!([]), json!({ "a": 1 })];
    for campaign in campaigns {
        let ask = json!({ "scope": SCOPE, "query": "x", "campaign": campaign });
        assert_error(post(base, TOKEN, "recall", &ask).await, 400, "INVALID_REQUEST").await;
    }
}

#[tokio::test]
async fn v08a_11_12_15_a_person_promotes_a_lesson_once_and_it_goes_with_its_reviews() {
    let dir = tempfile::tempdir().unwrap();
    let server = server_with_person(dir.path());
    let base = &server.base;
    let sent = send(base, &review("user:asha", &json!({}))).await;
    let id = sent["review"]["belief_id"].as_str().unwrap();
    let promote =
        async |token: &str, body: &Value| post(base, token, "beliefs/promote", body).await;
    let mut errors = vec![];
    let missing = Uuid::nil().to_string();
    for (token, id) in [(TOKEN, id), (TOKEN, missing.as_str()), (PERSON_TOKEN, missing.as_str())] {
        errors.push(assert_error(promote(token, &promotion(id)).await, 403, "FORBIDDEN").await);
    }
    assert_hidden(&errors, &[id.into(), "directories".into()]);
    assert!(errors.iter().all(|error| *error == errors[0]));
    let mut other = promotion(id);
    other["decision"] = json!("approve");
    assert_error(promote(PERSON_TOKEN, &other).await, 409, "NO_MAJORITY").await;
    let first = promote(PERSON_TOKEN, &promotion(id)).await;
    assert_eq!(first.status(), 201);
    let first: Value = first.json().await.unwrap();
    let again: Value = promote(PERSON_TOKEN, &promotion(id)).await.json().await.unwrap();
    assert_eq!((&again["event_id"], &again["replayed"]), (&first["event_id"], &json!(true)));
    other = promotion(id);
    other["value"] = json!(true);
    assert_error(promote(PERSON_TOKEN, &other).await, 409, "PAYLOAD_MISMATCH").await;
    let ask = json!({ "scope": "org:demo", "subject": "list vendors" });
    let policies = async || {
        let answer = post(base, PERSON_TOKEN, "facts/ask", &ask).await;
        let answer: Value = answer.json().await.unwrap();
        answer["claims"].as_array().unwrap().len()
    };
    assert_eq!(policies().await, 1);
    let erase = json!({ "scope": SCOPE, "event_ids": [sent["event_id"]] });
    let erased = post(base, TOKEN, "events/erase", &erase).await;
    assert_eq!(erased.status(), 202);
    let erased: Value = erased.json().await.unwrap();
    assert_eq!(erased["erasures"].as_array().unwrap().len(), 1);
    assert_eq!(policies().await, 0);
    assert_error(promote(PERSON_TOKEN, &promotion(id)).await, 409, "ERASED").await;
    assert_error(belief(base, TOKEN, id).await, 404, "NOT_FOUND").await;
}

#[tokio::test]
async fn v08a_16_a_lookup_cannot_tell_a_foreign_belief_from_none() {
    let dir = tempfile::tempdir().unwrap();
    let server = server_with_person(dir.path());
    let base = &server.base;
    let mut sent = review("user:asha", &json!({}));
    sent["scope"] = json!(SCOPE);
    let sent = send(base, &sent).await;
    let id = sent["review"]["belief_id"].as_str().unwrap();
    assert_eq!(belief(base, PERSON_TOKEN, id).await.status(), 200);
    let unknown =
        assert_error(belief(base, TOKEN, &Uuid::nil().to_string()).await, 404, "NOT_FOUND");
    let unknown = unknown.await;
    assert_hidden(&[unknown], &["directories".into()]);
    assert_error(belief(base, "wrong", id).await, 401, "UNAUTHENTICATED").await;
    assert_error(belief(base, TOKEN, "no-id").await, 404, "NOT_FOUND").await;
}

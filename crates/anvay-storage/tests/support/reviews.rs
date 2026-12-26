//! Reviews, and what is made of them.
#![allow(dead_code)] // Each test file uses its own part of these helpers.

use anvay_core::{
    Action, CaptureRequest, Cardinality, Claim, Content, Decision, Principal, ScopePath, Timestamp,
    Topic,
};
use anvay_storage::{Belief, Identity, Promotion, Store};
use serde_json::{Value, json};
use uuid::Uuid;

use super::erasures::eraser;
use super::facts::{ALWAYS, scope};
use super::{NOW, SCOPE, grant, request};

pub const POLICIES: &str = "org:demo";

/// An agent that may do everything in the scope of the reviews.
pub fn agent(store: &Store) -> Identity {
    eraser(store, "agent")
}

/// A person who may promote what the agent's scope has learned.
pub fn person(store: &Store, agent: &Identity) -> Identity {
    let (tenant, name) = (agent.tenant(), "user:lena");
    let principal = Principal::parse(name).unwrap();
    store.add_credential(tenant, &principal, "lena", None).unwrap();
    store.put_grant(tenant, &grant(name, SCOPE, Action::Recall)).unwrap();
    for action in [Action::Promote, Action::Recall, Action::Lookup, Action::Erase] {
        store.put_grant(tenant, &grant(name, POLICIES, action)).unwrap();
    }
    store.authenticate("lena", NOW).unwrap()
}

/// Asha's rejection of directories in a US payroll campaign.
pub fn rejection() -> Value {
    json!({
        "subject": "directories", "decision": "reject", "reviewer": "user:asha",
        "campaign": { "country": "US", "product": "payroll" },
        "decided_at": "2026-01-05T00:00:00Z",
    })
}

pub fn with(mut review: Value, changes: Value) -> Value {
    let (review_map, Value::Object(changes)) = (review.as_object_mut().unwrap(), changes) else {
        unreachable!("changes are an object")
    };
    review_map.extend(changes);
    review
}

pub fn review_request(review: &Value, key: Option<&str>) -> CaptureRequest {
    let content = Content::Json { data: json!({ "review": review }) };
    CaptureRequest {
        content,
        // After all that the tests decide.
        observed_at: Timestamp::parse_rfc3339("2026-06-01T00:00:00Z").unwrap(),
        idempotency_key: key.map(str::to_owned),
        ..request("")
    }
}

pub fn send_review(store: &Store, caller: &Identity, review: &Value) -> Uuid {
    store.capture(caller, &review_request(review, None), || NOW).unwrap().event_id
}

pub fn topic(review: &Value) -> Topic {
    let campaign = serde_json::from_value(review["campaign"].clone()).unwrap_or_default();
    Topic::new(review["subject"].as_str().unwrap(), &campaign).unwrap()
}

pub fn belief(store: &Store, caller: &Identity, review: &Value) -> Option<Belief> {
    store.belief(caller, topic(review).id(&scope(SCOPE)), || NOW).unwrap()
}

/// How many approve and reject.
pub fn tally(store: &Store, caller: &Identity, review: &Value) -> (u32, u32) {
    belief(store, caller, review).map_or((0, 0), |belief| {
        (belief.reviewers(Decision::Approve), belief.reviewers(Decision::Reject))
    })
}

pub fn promotion(belief_id: Uuid) -> Promotion {
    let (subject, predicate) = ("list vendors".to_owned(), "use in payroll campaigns".to_owned());
    Promotion {
        belief_id,
        decision: Decision::Reject,
        target: ScopePath::parse(POLICIES).unwrap(),
        claim: Claim { subject, predicate, qualifiers: [].into() },
        value: json!("no"),
        cardinality: Cardinality::One,
        valid: ALWAYS,
        reason: "They do not reach buyers.".into(),
        idempotency_key: None,
    }
}

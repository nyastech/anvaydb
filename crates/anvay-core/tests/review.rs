//! V08a: which reviews count, and where they apply.
#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;

use anvay_core::{
    CaptureRequest, Content, Decision, Modality, Principal, Review, ScopePath, Timestamp, Topic,
    score,
};
use serde_json::{Value, json};

fn read(review: &Value, by: &str) -> Result<Option<Review>, &'static str> {
    let request = CaptureRequest {
        scope: ScopePath::parse("org:demo").unwrap(),
        modality: Modality::Feedback,
        content: Content::Json { data: json!({ "note": "kept", "review": review }) },
        observed_at: Timestamp::from_micros(7),
        labels: Vec::new(),
        idempotency_key: None,
    };
    Review::read(&request, &Principal::parse(by).unwrap()).map_err(|error| error.field)
}

fn campaign(names: &[(&str, &str)]) -> BTreeMap<String, String> {
    names.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())).collect()
}

#[test]
fn v08a_10_only_a_well_formed_review_of_a_known_reviewer_counts() {
    let good = json!({
        "subject": " Company  Directories", "decision": "reject", "reviewer": "user:asha",
        "campaign": { "Country": "US" }, "reason": "They list HR vendors.", "id": "r1",
        "decided_at": "1970-01-01T00:00:00.000005Z",
    });
    let review = read(&good, "agent:scout").unwrap().unwrap();
    assert_eq!(review.topic.subject, "company directories");
    assert_eq!(review.topic.campaign, campaign(&[("country", "us")]));
    assert_eq!((review.decision, review.decided_at.as_micros()), (Decision::Reject, 5));
    assert_eq!(review.reason.as_deref(), Some("They list HR vendors."));

    let changed = |field: &str, value: Value| {
        let mut review = good.clone();
        review[field] = value;
        read(&review, "agent:scout").map(|_| ())
    };
    assert_eq!(changed("campain", json!({})), Err("review"), "a misspelt field");
    assert_eq!(changed("decision", json!("maybe")), Err("review"));
    assert_eq!(changed("decision", json!({ "reject": null })), Err("review"));
    let in_order = json!(["directories", "reject", {}, "user:asha", null, null, null]);
    assert_eq!(read(&in_order, "agent:scout"), Err("review"), "not an object");
    assert_eq!(changed("subject", json!(" ")), Err("subject"));
    assert_eq!(changed("subject", json!("two\nlines")), Err("subject"));
    assert_eq!(changed("campaign", json!({ "a": "x", "A": "y" })), Err("campaign"));
    assert_eq!(changed("reviewer", json!("asha")), Err("reviewer"));
    assert_eq!(changed("reviewer", Value::Null), Err("reviewer"), "nobody knows whose it is");
    assert_eq!(changed("id", json!("")), Err("id"));
    assert_eq!(changed("decided_at", json!("yesterday")), Err("decided_at"));
    let later = json!("1970-01-01T00:00:00.000008Z");
    assert_eq!(changed("decided_at", later), Err("decided_at"), "after it was observed");
    assert_eq!(changed("reason", json!("x".repeat(8193))), Err("reason"));

    let own = json!({ "subject": "directories", "decision": "approve" });
    assert_eq!(read(&own, "user:ben").unwrap().unwrap().reviewer.as_str(), "user:ben");
    assert_eq!(read(&own, "service:sync").unwrap_err(), "reviewer");
}

#[test]
fn v08a_10_other_events_have_no_review() {
    let mut request = CaptureRequest {
        scope: ScopePath::parse("org:demo").unwrap(),
        modality: Modality::Observation,
        content: Content::Text { text: "review: reject".to_owned() },
        observed_at: Timestamp::from_micros(7),
        labels: Vec::new(),
        idempotency_key: None,
    };
    let by = Principal::parse("user:ben").unwrap();
    assert_eq!(Review::read(&request, &by), Ok(None));
    request.content = Content::Json { data: json!(["review"]) };
    assert_eq!(Review::read(&request, &by), Ok(None));
    let review = json!({ "review": { "subject": "a", "decision": "reject" } });
    request.content = Content::Json { data: review };
    assert_eq!(Review::read(&request, &by).unwrap_err().field, "modality");
}

#[test]
fn v08a_05_a_lesson_applies_to_its_own_campaign_and_narrower_ones() {
    let topic = |names| Topic::new("directories", &campaign(names)).unwrap();
    let lesson = topic(&[("country", "US"), ("product", "Payroll")]);
    let asked = |names| lesson.applies_to(&topic(names).campaign);
    assert!(asked(&[("country", "us"), ("product", "payroll")]));
    assert!(asked(&[("country", "US"), ("product", "payroll"), ("size", "small")]));
    assert!(!asked(&[("country", "UK"), ("product", "payroll")]));
    assert!(!asked(&[("country", "US")]));
    assert!(!asked(&[]));
    assert!(topic(&[]).applies_to(&campaign(&[("country", "uk")])), "it holds everywhere");
}

#[test]
fn v08a_00_each_topic_of_a_scope_has_its_own_id() {
    let (one, two) = (ScopePath::parse("org:a").unwrap(), ScopePath::parse("org:b").unwrap());
    let topic = |subject, names| Topic::new(subject, &campaign(names)).unwrap();
    let ids = [
        topic("ab", &[]).id(&one),
        topic("ab", &[]).id(&two),
        topic("a", &[("b", "c")]).id(&one),
        topic("a", &[("c", "b")]).id(&one),
        topic("a", &[("b", "c"), ("d", "e")]).id(&one),
    ];
    assert_eq!(ids.iter().collect::<std::collections::BTreeSet<_>>().len(), ids.len());
    assert_eq!(topic("AB ", &[]).id(&one), ids[0]);
}

#[test]
fn v08a_02_the_score_only_orders() {
    assert!((score(0, 0) - 0.5).abs() < f64::EPSILON);
    assert!(score(3, 0) > score(1, 0) && score(3, 1) > score(3, 2));
    assert!((score(2, 2) - 0.5).abs() < f64::EPSILON);
}

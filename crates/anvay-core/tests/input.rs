#![allow(clippy::unwrap_used)] // Helpers outside #[test] functions.

use anvay_core::{CaptureRequest, Content, Modality, Principal, ScopePath, Timestamp};
use serde_json::{Value, json};

fn request(content: Content) -> CaptureRequest {
    CaptureRequest {
        scope: ScopePath::parse("org:demo/ws:a").unwrap(),
        modality: Modality::Feedback,
        content,
        observed_at: Timestamp::parse_rfc3339("2026-12-23T06:00:00Z").unwrap(),
        labels: vec!["review".into()],
        idempotency_key: Some("k1".into()),
    }
}

fn json_request(raw: &str) -> CaptureRequest {
    request(Content::Json { data: serde_json::from_str(raw).unwrap() })
}

#[test]
fn v03a_10_object_key_order_does_not_change_the_fingerprint() {
    let first = json_request(r#"{"a":{"x":1,"y":[2,3]},"b":2}"#).fingerprint();
    assert_eq!(first, json_request(r#"{"b":2,"a":{"y":[2,3],"x":1}}"#).fingerprint());
    assert_ne!(first, json_request(r#"{"b":2,"a":{"y":[3,2],"x":1}}"#).fingerprint());
}

#[test]
fn v03a_04_every_payload_field_changes_the_fingerprint() {
    let base = request(Content::Text { text: "hello".into() });
    let mut changed = vec![base.clone(); 4];
    changed[0].content = Content::Text { text: "hello!".into() };
    changed[1].labels.clear();
    changed[2].modality = Modality::Observation;
    changed[3].observed_at = Timestamp::from_micros(0);
    for other in changed {
        assert_ne!(base.fingerprint(), other.fingerprint());
    }
}

#[test]
fn v03a_08_empty_content_and_bad_limits_are_rejected() {
    for data in [Value::Null, json!({}), json!([]), json!(" ")] {
        assert!(request(Content::Json { data }).validate().is_err());
    }
    assert!(request(Content::Text { text: " \n".into() }).validate().is_err());
    let mut long_key = request(Content::Text { text: "ok".into() });
    assert!(long_key.validate().is_ok());
    long_key.idempotency_key = None;
    assert!(long_key.validate().is_ok());
    for key in [String::new(), "k".repeat(257)] {
        long_key.idempotency_key = Some(key);
        assert!(long_key.validate().is_err());
    }
}

#[test]
fn json_nesting_is_limited_so_stored_events_can_be_read() {
    let nested = |depth| json_request(&format!("{}1{}", "[".repeat(depth), "]".repeat(depth)));
    assert!(nested(64).validate().is_ok());
    assert!(nested(65).validate().is_err());
}

#[test]
fn v03a_08_unknown_modality_and_mixed_formats_do_not_parse() {
    for modality in [json!("telepathy"), json!({ "feedback": null }), json!(1), Value::Null] {
        assert!(serde_json::from_value::<Modality>(modality).is_err());
    }
    for content in [
        json!({ "kind": 0, "text": "a" }),
        json!({ "kind": "text", "text": "a", "data": null }),
        json!({ "kind": "json", "text": "a" }),
        json!({ "kind": "text" }),
    ] {
        assert!(serde_json::from_value::<Content>(content).is_err());
    }
    for content in [Content::Text { text: "a".into() }, Content::Json { data: json!([1]) }] {
        let stored = serde_json::to_value(&content).unwrap();
        assert_eq!(serde_json::from_value::<Content>(stored).unwrap(), content);
    }
    let both = json!({"kind": "text", "text": "a", "data": {}});
    assert!(serde_json::from_value::<Content>(both).is_err());
}

#[test]
fn v03a_08_times_must_be_rfc3339() {
    for raw in [
        "",
        "yesterday",
        "2026-12-23",
        "2026-13-01T00:00:00Z",
        "2026-12-23T06:00:00",
        "2026-12-23X06:00:00Z",
        "2026-12-23 06:00:00Z",
    ] {
        assert!(Timestamp::parse_rfc3339(raw).is_err(), "{raw}");
    }
    for raw in ["9999-12-31T23:59:59-01:00", "0000-01-01T00:00:00+01:00"] {
        assert!(Timestamp::parse_rfc3339(raw).is_err(), "{raw}");
    }
    for raw in [
        "2026-12-23T06:00:00.0000001Z",
        "2026-12-23T06:00:00.0000000001+00:00",
        "2016-12-31T23:59:60Z",
    ] {
        assert!(Timestamp::parse_rfc3339(raw).is_err(), "{raw}");
    }
    assert!(Timestamp::parse_rfc3339("2026-12-23T06:00:00.1234560000000Z").is_ok());
    let micros = Timestamp::parse_rfc3339("2026-12-23T06:00:00.000001Z").unwrap();
    assert_eq!(micros.to_rfc3339().unwrap(), "2026-12-23T06:00:00.000001Z");
    let shifted = Timestamp::parse_rfc3339("2026-12-23T11:30:00+05:30").unwrap();
    assert_eq!(shifted.to_rfc3339().unwrap(), "2026-12-23T06:00:00Z");
}

#[test]
fn malformed_scopes_and_actors_are_rejected() {
    for raw in ["", "org", "org:", ":x", "org:a//ws:b", "org:a/", "ORG:a", "org: a", "org:a\n"] {
        assert!(ScopePath::parse(raw).is_err(), "{raw:?}");
    }
    assert!(ScopePath::parse(&vec!["a:b"; 17].join("/")).is_err());
    assert_ne!(ScopePath::parse("user:Ann"), ScopePath::parse("user:ann"));
    assert!(Principal::parse("robot:x").is_err());
    assert!(serde_json::from_value::<ScopePath>(json!("org")).is_err());
}

#[test]
fn repeated_object_keys_are_refused_at_any_depth() {
    let parse = |data: &str| {
        serde_json::from_str::<Content>(&format!(r#"{{"kind":"json","data":{data}}}"#))
    };
    for data in [r#"{"x":1,"x":2}"#, r#"[{"a":{"x":1,"\u0078":1}}]"#] {
        assert!(parse(data).is_err(), "{data}");
    }
    let data = json!({ "a": [null, true, -1, 2, 0.5, "s", { "a": {} }] });
    assert_eq!(parse(&data.to_string()).unwrap(), Content::Json { data });
}

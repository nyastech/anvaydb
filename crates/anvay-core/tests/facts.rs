//! The interval rules, without storage.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::collections::BTreeMap;

use anvay_core::{
    Basis, Cardinality, Claim, Correction, Principal, ScopePath, Span, Timestamp, Version,
    check_value, conflicts, correct, normalize,
};
use serde_json::{Value, json};

const NOTHING: [Value; 0] = [];

fn at(day: &str) -> Timestamp {
    Timestamp::parse_rfc3339(&format!("2026-{day}T00:00:00Z")).unwrap()
}

const fn beside(moment: Timestamp, micros: i64) -> Timestamp {
    Timestamp::from_micros(moment.as_micros() + micros)
}

const fn from(start: Timestamp) -> Span {
    Span { from: start, to: None }
}

const fn between(start: Timestamp, end: Timestamp) -> Span {
    Span { from: start, to: Some(end) }
}

fn basis() -> Basis {
    Basis { actor: Principal::parse("user:a").unwrap(), sources: vec![], reason: None }
}

fn set(value: &Value, valid: Span) -> Correction {
    Correction { value: Some(value.clone()), valid, replaces: None }
}

fn apply(versions: &mut Vec<Version>, correction: &Correction, now: Timestamp) {
    let open: Vec<usize> =
        (0..versions.len()).filter(|i| versions[*i].recorded.to.is_none()).collect();
    let known: Vec<Version> = open.iter().map(|i| versions[*i].clone()).collect();
    let outcome = correct(&known, correction, &basis(), now);
    for closed in outcome.closed {
        versions[open[closed]].recorded.to = Some(now);
    }
    versions.extend(outcome.added);
}

fn answers(versions: &[Version], valid_at: Timestamp, known_at: Timestamp) -> Vec<Value> {
    let held = versions.iter().filter(|version| version.holds(valid_at, known_at));
    held.map(|version| version.value.clone()).collect()
}

fn budget() -> Vec<Version> {
    let mut versions = Vec::new();
    apply(&mut versions, &set(&json!(500_000), from(at("01-01"))), at("01-01"));
    apply(&mut versions, &set(&json!(800_000), from(at("02-01"))), at("02-10"));
    versions
}

#[test]
fn the_budget_examples_have_the_expected_answers() {
    let versions = budget();
    for (valid_at, known_at, expected) in
        [("02-05", "02-06", 500_000), ("02-05", "02-11", 800_000), ("01-20", "02-11", 500_000)]
    {
        assert_eq!(answers(&versions, at(valid_at), at(known_at)), [json!(expected)]);
    }
}

#[test]
fn a_start_belongs_to_its_span_and_an_end_does_not() {
    let versions = budget();
    let known = at("02-11");
    assert_eq!(answers(&versions, beside(at("02-01"), -1), known), [json!(500_000)]);
    assert_eq!(answers(&versions, at("02-01"), known), [json!(800_000)]);
    assert_eq!(answers(&versions, at("02-05"), beside(at("02-10"), -1)), [json!(500_000)]);
    assert_eq!(answers(&versions, at("02-05"), at("02-10")), [json!(800_000)]);
    assert_eq!(answers(&versions, beside(at("01-01"), -1), known), NOTHING);
}

#[test]
fn a_correction_inside_a_span_leaves_both_sides() {
    let mut versions = budget();
    let middle = between(at("03-01"), at("04-01"));
    apply(&mut versions, &Correction { value: None, valid: middle, replaces: None }, at("05-01"));
    let known = at("05-02");
    assert_eq!(answers(&versions, beside(at("03-01"), -1), known), [json!(800_000)]);
    assert_eq!(answers(&versions, at("03-01"), known), NOTHING);
    assert_eq!(answers(&versions, beside(at("04-01"), -1), known), NOTHING);
    assert_eq!(answers(&versions, at("04-01"), known), [json!(800_000)]);
    assert_eq!(answers(&versions, at("03-15"), at("04-15")), [json!(800_000)]);
}

#[test]
fn one_of_many_values_is_replaced_without_the_others() {
    let mut versions = Vec::new();
    let all = from(at("01-01"));
    for name in ["ada", "ben", "cy"] {
        let correction = Correction { replaces: Some(json!(name)), ..set(&json!(name), all) };
        apply(&mut versions, &correction, at("01-01"));
    }
    let later = from(at("02-01"));
    let swap = Correction { replaces: Some(json!("ben")), ..set(&json!("cy"), later) };
    apply(&mut versions, &swap, at("02-02"));
    let mut now = answers(&versions, at("02-03"), at("02-03"));
    now.sort_by_key(ToString::to_string);
    assert_eq!(now, [json!("ada"), json!("cy")]);
}

#[test]
fn unverified_versions_neither_conflict_nor_close() {
    let mut versions = budget();
    let all = from(at("01-01"));
    for version in &mut versions {
        version.verified = false;
    }
    assert!(!conflicts(&versions, Cardinality::One, &json!(1), &all));
    let outcome = correct(&versions, &set(&json!(1), all), &basis(), at("03-01"));
    assert_eq!((outcome.closed.len(), outcome.added.len()), (0, 1));
}

#[test]
fn only_competing_values_that_overlap_conflict() {
    let open: Vec<_> = budget().into_iter().filter(|v| v.recorded.to.is_none()).collect();
    let before = between(at("01-01"), at("01-02"));
    let earlier = Span { from: beside(at("01-01"), -9), to: Some(at("01-01")) };
    assert!(conflicts(&open, Cardinality::One, &json!(1), &before));
    assert!(!conflicts(&open, Cardinality::One, &json!(1), &earlier));
    assert!(!conflicts(&open, Cardinality::Many, &json!(1), &before));
    assert!(conflicts(&open, Cardinality::Many, &json!(500_000), &before));
}

#[test]
fn a_claim_has_one_id_and_different_claims_have_different_ones() {
    let claim = |subject: &str, predicate: &str, qualifiers: &[(&str, &str)]| Claim {
        subject: subject.into(),
        predicate: predicate.into(),
        qualifiers: qualifiers.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect(),
    };
    let same = claim("a", "b", &[("x", "1"), ("y", "2")]);
    let scope = ScopePath::parse("org:o").unwrap();
    assert_eq!(same.id(&scope), claim("a", "b", &[("y", "2"), ("x", "1")]).id(&scope));
    assert_ne!(same.id(&scope), same.id(&ScopePath::parse("org:p").unwrap()));
    for other in [
        claim("ab", "", &[]),
        claim("a", "b", &[]),
        claim("a", "b", &[("x", "1")]),
        claim("a", "b", &[("x", "1y"), ("", "2")]),
        claim("b", "a", &[("x", "1"), ("y", "2")]),
    ] {
        assert_ne!(same.id(&scope), other.id(&scope));
    }
}

#[test]
fn only_whole_numbers_are_written_differently() {
    for (given, expected) in [
        (json!(5.0), json!(5)),
        (json!(-0.0), json!(0)),
        (json!(-7.0), json!(-7)),
        // Not the exact value of the nearest double, which nobody sent.
        (json!(1.234_567_890_123_456_8e18), json!(1_234_567_890_123_456_800_i64)),
        (json!(-1.234_567_890_123_456_8e18), json!(-1_234_567_890_123_456_800_i64)),
        (json!(1e19), json!(10_000_000_000_000_000_000_u64)),
    ] {
        assert_eq!(normalize(given), expected);
    }
    for value in [json!(5.5), json!(1e30), json!(u64::MAX), json!(i64::MIN), json!("5.0")] {
        assert_eq!(normalize(value.clone()), value);
    }
}

#[test]
fn invalid_claims_spans_and_values_are_refused() {
    let day = at("01-01");
    assert!(between(day, day).validate().is_err());
    assert!(between(day, beside(day, -1)).validate().is_err());
    assert!(from(Timestamp::from_micros(i64::MAX)).validate().is_err());
    assert!(between(day, beside(day, 1)).validate().is_ok());
    for value in
        [json!(null), json!([]), json!({}), json!(" "), json!("x".repeat(4_097)), json!("a\0")]
    {
        assert!(check_value(&value).is_err());
    }
    for value in [json!(0), json!(false), json!("x".repeat(4_096)), json!("a\n\tb")] {
        assert!(check_value(&value).is_ok());
    }
    for subject in ["", " a", "a\n", "a\u{2028}b", "a\u{85}b", &"x".repeat(257)] {
        let qualifiers = BTreeMap::new();
        let claim = Claim { subject: subject.into(), predicate: "p".into(), qualifiers };
        assert!(claim.validate().is_err());
    }
}

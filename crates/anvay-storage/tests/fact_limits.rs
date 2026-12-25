//! What keeps facts usable: unverified values apart, bounded work, and damage that
//! stays where it is.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use anvay_core::{Action, Cardinality, Correction, Principal};
use anvay_storage::{Answer, FactChange, FactRequest, Identity, Question, Store, StoreError};
use rocksdb::IteratorMode;
use serde_json::{Value, json};
use support::facts::*;
use support::{NOW, SCOPE, database, grant, login, open};

fn ask(store: &Store, caller: &Identity, predicate: Option<&str>, known: Option<i64>) -> Answer {
    let question = Question {
        subject: "launch".into(),
        predicate: predicate.map(Into::into),
        qualifiers: [].into(),
        valid_at: Some(at(5)),
        known_at: known.map(at),
        limit: 10,
    };
    store.ask(caller, &scope(SCOPE), &question, || NOW).unwrap()
}

/// These tests are not about the disk, which would take most of their time.
fn in_memory() -> tempfile::TempDir {
    tempfile::tempdir_in("/dev/shm").or_else(|_| tempfile::tempdir()).unwrap()
}

fn unverified(store: &Store, caller: &Identity, known: Option<i64>) -> Vec<Value> {
    let versions = claims(store, caller, 5, known).into_iter().flat_map(|claim| claim.versions);
    versions.filter(|version| !version.verified).map(|version| version.value).collect()
}

fn invalid(store: &Store, caller: &Identity, fact: &FactRequest) -> bool {
    matches!(store.change_fact(caller, fact, || at(9_000)), Err(StoreError::Invalid(_)))
}

#[test]
fn v07_10_unverified_values_never_get_in_the_way_of_verified_ones() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = decider(&store, "t");
    // Said before there is a verified value, with another cardinality.
    assert_eq!(send(&store, &caller, &guess(json!(-1)), 1), 0);
    assert_eq!(claims(&store, &caller, 5, None)[0].cardinality, None);
    let member = |value: &str| {
        let (value, cardinality) = (json!(value), Cardinality::Many);
        fact(FactChange::Record { value, valid: ALWAYS, verified: true, cardinality })
    };
    assert_eq!(send(&store, &caller, &member("ada"), 2), 1);
    for number in 0..300 {
        send(&store, &caller, &guess(json!(number)), 10 + number);
    }
    assert_eq!(values(&store, &caller, 5, None), [json!("ada")]);
    // The revision seen before all of them is still the right one.
    assert_eq!(send(&store, &caller, &member("ben"), 1_000), 2);
    let correction = Correction { value: None, valid: span(2, 9), replaces: Some(json!("ada")) };
    let correction = fact(FactChange::Correct { correction, based_on: 2 });
    assert_eq!(send(&store, &caller, &correction, 1_001), 3);
    assert_eq!(values(&store, &caller, 5, None), [json!("ben")]);
    // The newest are known now, and the others were known at their time.
    let newest: Vec<_> = (250..300).map(|number| json!(number)).collect();
    assert_eq!(unverified(&store, &caller, None), newest);
    let then = unverified(&store, &caller, Some(110));
    assert_eq!(then, (51..=100).map(|number| json!(number)).collect::<Vec<_>>());
}

#[test]
fn v07_10_a_repeated_unverified_value_is_there_once() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = decider(&store, "t");
    for (value, now) in [(1, 10), (2, 11), (2, 12), (1, 13)] {
        send(&store, &caller, &guess(json!(value)), now);
    }
    assert_eq!(unverified(&store, &caller, None), [2, 1]);
    assert_eq!(unverified(&store, &caller, Some(11)).len(), 2);
    // Another span, or another author, is another statement.
    let cardinality = Cardinality::One;
    let valid = span(0, 100);
    send(
        &store,
        &caller,
        &fact(FactChange::Record { value: json!(1), valid, verified: false, cardinality }),
        14,
    );
    let other = Principal::parse("agent:two").unwrap();
    store.add_credential(caller.tenant(), &other, "two", None).unwrap();
    store.put_grant(caller.tenant(), &grant("agent:two", SCOPE, Action::Assert)).unwrap();
    send(&store, &login(&store, "two"), &guess(json!(1)), 15);
    assert_eq!(unverified(&store, &caller, None), [2, 1, 1, 1]);
}

#[test]
fn v07_08_a_withdrawal_tells_who_made_it_and_why() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = decider(&store, "t");
    send(&store, &caller, &record(json!("a"), ALWAYS), 10);
    let mut withdrawal = correct(None, ALWAYS, 1);
    withdrawal.reason = Some("cancelled".into());
    send(&store, &caller, &withdrawal, 20);
    assert_eq!(claims(&store, &caller, 5, None), []);
    let old = claims(&store, &caller, 5, Some(19)).remove(0).versions.remove(0);
    let closed_by = old.closed_by.unwrap();
    assert_eq!((old.recorded.to, old.basis.reason), (Some(at(20)), None));
    assert_eq!(closed_by.actor, *caller.principal());
    assert_eq!(closed_by.reason.as_deref(), Some("cancelled"));
}

#[test]
fn v07_09_whole_numbers_are_one_value_however_they_are_written() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = decider(&store, "t");
    let number = |value| {
        let cardinality = Cardinality::Many;
        fact(FactChange::Record { value, valid: ALWAYS, verified: true, cardinality })
    };
    send(&store, &caller, &number(json!(5)), 1);
    let again = store.change_fact(&caller, &number(json!(5.0)), || at(2));
    assert!(matches!(again, Err(StoreError::FactConflict { .. })));
    let correction =
        Correction { value: Some(json!(5.5)), valid: ALWAYS, replaces: Some(json!(5.0)) };
    send(&store, &caller, &fact(FactChange::Correct { correction, based_on: 1 }), 3);
    assert_eq!(values(&store, &caller, 5, None), [json!(5.5)]);
}

#[test]
fn a_correction_needs_a_revision_that_existed() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = decider(&store, "t");
    assert!(invalid(&store, &caller, &correct(Some(json!(1)), ALWAYS, 0)));
    send(&store, &caller, &guess(json!(1)), 1);
    assert!(invalid(&store, &caller, &correct(Some(json!(1)), ALWAYS, 0)));
    let early = store.change_fact(&caller, &correct(Some(json!(1)), ALWAYS, 1), || at(2));
    assert!(matches!(early, Err(StoreError::FactChanged { revision: 0 })));
}

#[test]
fn a_claim_has_at_most_200_verified_spans() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = decider(&store, "t");
    for start in 0..200 {
        send(&store, &caller, &record(json!(start), span(start * 10, start * 10 + 9)), start);
    }
    let next = record(json!("next"), span(5_000, 5_001));
    assert!(invalid(&store, &caller, &next));
    send(&store, &caller, &correct(None, span(0, 10), 200), 300);
    send(&store, &caller, &next, 301);
}

/// Each change of a value this large counts as several reads.
fn large(number: i64) -> Value {
    json!(format!("{number} {}", "x".repeat(4_000)))
}

#[test]
fn a_long_history_does_not_keep_old_answers_from_being_found() {
    let dir = in_memory();
    let store = open(dir.path());
    let caller = decider(&store, "t");
    // One version stays known through all the changes of the others.
    send(&store, &caller, &record(json!("kept"), span(1_000, 2_000)), 1);
    send(&store, &caller, &record(large(1), span(0, 10)), 2);
    for number in 2..4_500_u32 {
        let (value, seen) = (large(number.into()), u64::from(number));
        send(&store, &caller, &correct(Some(value), span(0, 10), seen), i64::from(number) + 1);
    }
    let mut other = record(json!("other"), ALWAYS);
    other.claim.predicate = "owner".into();
    send(&store, &caller, &other, 0);
    for number in [1, 2, 3, 2_000, 4_498, 4_499] {
        let answer = ask(&store, &caller, None, Some(number + 1));
        let has = |value| answer.claims.iter().any(|claim| claim.versions[0].value == value);
        // Reading all that was closed later would have used up the question.
        assert!(has(large(number)) && has(json!("other")) && !answer.more, "{number}");
        assert!(values(&store, &caller, 1_500, Some(number + 1)).contains(&json!("kept")));
    }
}

#[test]
fn many_claims_end_an_answer_but_a_named_one_is_always_found() {
    let dir = in_memory();
    let store = open(dir.path());
    let caller = decider(&store, "t");
    let mut expired = record(json!(1), span(0, 1));
    for number in 0..4_500 {
        let long = |name: usize| (format!("{name}{}", "n".repeat(250)), "v".repeat(250));
        expired.claim.qualifiers = (0..8).map(long).collect();
        expired.claim.qualifiers.insert("0".into(), number.to_string());
        expired.claim.qualifiers.pop_last();
        send(&store, &caller, &expired, 1);
    }
    let mut last = record(json!("z"), ALWAYS);
    send(&store, &caller, &last, 1);
    last.claim.predicate = "owner".into();
    send(&store, &caller, &last, 1);
    let answer = ask(&store, &caller, None, None);
    assert!(answer.more && !answer.unreadable);
    for predicate in ["budget", "owner"] {
        let answer = ask(&store, &caller, Some(predicate), None);
        assert_eq!(answer.claims.len(), 1);
        assert_eq!(answer.claims[0].claim.predicate, predicate);
        assert_eq!(answer.more, predicate == "budget");
    }
}

#[test]
fn looking_through_histories_counts_as_reading() {
    const YEAR: i64 = 365 * 86_400_000_000;
    let dir = in_memory();
    let store = open(dir.path());
    let caller = decider(&store, "t");
    for number in 0..600 {
        let mut fact = record(json!(1), span(0, 1));
        fact.claim.predicate = format!("p{number}");
        send(&store, &caller, &fact, 0);
        let FactChange::Record { valid, .. } = &mut fact.change else { return };
        *valid = span(1, 2);
        send(&store, &caller, &fact, 2 * YEAR);
    }
    assert!(!ask(&store, &caller, None, None).more);
    // Each history has about 47 places that may hold a version known then.
    assert!(ask(&store, &caller, None, Some(YEAR)).more);
}

#[test]
fn a_damaged_claim_hides_no_other_and_is_reported() {
    let damage = |dir: &std::path::Path, kind: u8| {
        let database = database(dir);
        let family = database.cf_handle("knowledge").unwrap();
        for entry in database.iterator_cf(family, IteratorMode::Start) {
            let (key, value) = entry.unwrap();
            if key[0] == kind && String::from_utf8_lossy(&value).contains("budget 1") {
                database.put_cf(family, key, b"damaged").unwrap();
            }
        }
    };
    // The head of a claim, and a known version.
    for kind in [17, 19] {
        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path());
        let caller = decider(&store, "t");
        for predicate in ["budget 1", "budget 2", "owner"] {
            let mut fact = record(json!(predicate), ALWAYS);
            fact.claim.predicate = predicate.into();
            send(&store, &caller, &fact, 1);
        }
        drop(store);
        damage(dir.path(), kind);
        let store = open(dir.path());
        let caller = login(&store, "t");
        let all = ask(&store, &caller, None, None);
        assert_eq!((all.claims.len(), all.unreadable), (2, true));
        let named = ask(&store, &caller, Some("budget 1"), None);
        assert_eq!((named.claims.len(), named.unreadable), (0, true));
        let other = ask(&store, &caller, Some("owner"), None);
        assert_eq!((other.claims.len(), other.unreadable), (1, false));
    }
}

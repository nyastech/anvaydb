//! Facts in the store: conflicts, retries, access and crashes.
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

mod support;

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};

use anvay_core::{Action, Cardinality, Claim, Correction, ScopePath, Span, Timestamp};
use anvay_storage::{
    ClaimState, FactChange, FactRequest, FaultPoint, Identity, Options, Question, Store, StoreError,
};
use serde_json::{Value, json};
use support::{NOW, SCOPE, database, grant, login, open, request, tenant_with_access};
use uuid::Uuid;

const OTHER: &str = "org:demo/ws:b";

const fn at(micros: i64) -> Timestamp {
    Timestamp::from_micros(micros)
}

const fn span(from: i64, to: i64) -> Span {
    Span { from: at(from), to: Some(at(to)) }
}

const ALWAYS: Span = Span { from: at(0), to: None };

fn scope(path: &str) -> ScopePath {
    ScopePath::parse(path).unwrap()
}

fn decider(store: &Store, token: &str) -> Identity {
    let tenant = tenant_with_access(store, token);
    for action in [Action::Recall, Action::Assert, Action::Decide] {
        store.put_grant(tenant, &grant("agent:one", SCOPE, action)).unwrap();
    }
    login(store, token)
}

fn fact(change: FactChange) -> FactRequest {
    FactRequest {
        scope: scope(SCOPE),
        claim: Claim {
            subject: "launch".into(),
            predicate: "budget".into(),
            qualifiers: [].into(),
        },
        change,
        sources: vec![],
        reason: None,
        idempotency_key: None,
    }
}

fn record(value: Value, valid: Span) -> FactRequest {
    fact(FactChange::Record { value, valid, verified: true, cardinality: Cardinality::One })
}

fn guess(value: Value) -> FactRequest {
    let cardinality = Cardinality::One;
    fact(FactChange::Record { value, valid: ALWAYS, verified: false, cardinality })
}

fn correct(value: Option<Value>, valid: Span, based_on: u64) -> FactRequest {
    let correction = Correction { value, valid, replaces: None };
    fact(FactChange::Correct { correction, based_on })
}

fn claims(store: &Store, caller: &Identity, valid: i64, known: Option<i64>) -> Vec<ClaimState> {
    let question = Question {
        subject: "launch".into(),
        predicate: None,
        qualifiers: [].into(),
        valid_at: Some(at(valid)),
        known_at: known.map(at),
        limit: 10,
    };
    store.ask(caller, &scope(SCOPE), &question, || NOW).unwrap().claims
}

fn values(store: &Store, caller: &Identity, valid: i64, known: Option<i64>) -> Vec<Value> {
    let versions = claims(store, caller, valid, known).into_iter().flat_map(|c| c.versions);
    versions.filter(|version| version.verified).map(|version| version.value).collect()
}

fn send(store: &Store, caller: &Identity, fact: &FactRequest, now: i64) -> u64 {
    store.change_fact(caller, fact, || at(now)).unwrap().revision
}

#[test]
fn v07_05_a_late_value_answers_for_its_own_span_only() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = decider(&store, "t");
    send(&store, &caller, &record(json!("a"), span(100, 200)), 1_000);
    send(&store, &caller, &record(json!("b"), span(300, 400)), 1_001);
    send(&store, &caller, &record(json!("between"), span(220, 250)), 2_000);
    send(&store, &caller, &correct(Some(json!("before")), span(-50, 10), 3), 2_001);
    let edges = [-51, -50, 9, 10, 100, 199, 200, 219, 220, 249, 250, 300, 399, 400];
    let told = |known| edges.map(|valid| values(&store, &caller, valid, known));
    let expected = |late: bool| {
        edges.map(|valid| match valid {
            -50..10 if late => vec![json!("before")],
            100..200 => vec![json!("a")],
            220..250 if late => vec![json!("between")],
            300..400 => vec![json!("b")],
            _ => vec![],
        })
    };
    assert_eq!(told(Some(1_999)), expected(false));
    assert_eq!(told(None), expected(true));
}

#[test]
fn v07_09_many_values_overlap_and_one_can_be_corrected() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = decider(&store, "t");
    let member = |name: &str, valid| {
        let (value, cardinality) = (json!(name), Cardinality::Many);
        fact(FactChange::Record { value, valid, verified: true, cardinality })
    };
    let swap = |old: &str, new: Option<&str>, valid, based_on| {
        let (value, replaces) = (new.map(|new| json!(new)), Some(json!(old)));
        fact(FactChange::Correct { correction: Correction { value, valid, replaces }, based_on })
    };
    for name in ["ada", "ben", "cy"] {
        send(&store, &caller, &member(name, span(10, 100)), 1);
    }
    let twice = store.change_fact(&caller, &member("ben", span(90, 200)), || at(2));
    assert!(matches!(twice, Err(StoreError::FactConflict { revision: 3 })));
    let refused = |fact: &FactRequest| {
        assert!(matches!(store.change_fact(&caller, fact, || at(2)), Err(StoreError::Invalid(_))));
    };
    refused(&record(json!("dee"), ALWAYS));
    refused(&correct(Some(json!("dee")), ALWAYS, 3));
    refused(&swap("nobody", Some("dee"), ALWAYS, 3));
    refused(&swap("ben", None, span(100, 200), 3));
    // The new value is already there for a part of the time.
    send(&store, &caller, &swap("ben", Some("cy"), span(50, 120), 3), 3);
    let team = |valid| {
        let mut names = values(&store, &caller, valid, None);
        names.sort_by_key(ToString::to_string);
        names
    };
    assert_eq!(team(49), ["ada", "ben", "cy"]);
    assert_eq!(team(50), ["ada", "cy"]);
    assert_eq!(team(100), ["cy"]);
    assert_eq!(team(120), Vec::<Value>::new());
}

#[test]
fn v07_06_of_simultaneous_corrections_exactly_one_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = decider(&store, "t");
    send(&store, &caller, &record(json!(0), ALWAYS), 10);
    for round in 1..=5 {
        let start = Barrier::new(8);
        let results: Vec<_> = std::thread::scope(|threads| {
            let corrections: Vec<_> = (0..8)
                .map(|number| {
                    let (store, caller, start) = (&store, &caller, &start);
                    threads.spawn(move || {
                        let value = json!(format!("{round}.{number}"));
                        start.wait();
                        store.change_fact(caller, &correct(Some(value), ALWAYS, round), || at(20))
                    })
                })
                .collect();
            corrections.into_iter().map(|one| one.join().unwrap()).collect()
        });
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        let winner = results.iter().position(Result::is_ok).unwrap();
        for result in results.into_iter().filter_map(Result::err) {
            assert!(
                matches!(result, StoreError::FactChanged { revision } if revision == round + 1)
            );
        }
        assert_eq!(values(&store, &caller, 5, None), [json!(format!("{round}.{winner}"))]);
    }
}

#[test]
fn v07_07_another_verified_value_is_refused_unless_it_corrects() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = decider(&store, "t");
    send(&store, &caller, &record(json!(5), span(10, 20)), 1);
    let before = claims(&store, &caller, 15, None);
    for valid in [span(19, 30), span(0, 11), ALWAYS, span(12, 13)] {
        let result = store.change_fact(&caller, &record(json!(8), valid), || at(2));
        assert!(matches!(result, Err(StoreError::FactConflict { revision: 1 })));
    }
    assert_eq!(claims(&store, &caller, 15, None), before);
    // Next to it is not over it.
    send(&store, &caller, &record(json!(8), span(20, 30)), 3);
    send(&store, &caller, &record(json!(4), span(0, 10)), 4);
    let found = [9, 10, 19, 20].map(|valid| values(&store, &caller, valid, None));
    assert_eq!(found, [[json!(4)], [json!(5)], [json!(5)], [json!(8)]]);
}

#[test]
fn v07_08_every_earlier_answer_is_preserved() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = decider(&store, "t");
    send(&store, &caller, &record(json!("a"), ALWAYS), 10);
    send(&store, &caller, &correct(Some(json!("b")), span(100, 200), 1), 20);
    send(&store, &caller, &correct(None, span(150, 300), 2), 30);
    send(&store, &caller, &correct(Some(json!("c")), span(150, 160), 3), 40);
    drop(store);
    let store = open(dir.path());
    let caller = login(&store, "t");
    let told = |known| [120, 155, 180, 250, 300].map(|valid| values(&store, &caller, valid, known));
    let [a, b, c] = ["a", "b", "c"].map(|value| vec![json!(value)]);
    let none = Vec::new;
    assert_eq!(told(Some(9)), [none(), none(), none(), none(), none()]);
    assert_eq!(told(Some(19)), [a.clone(), a.clone(), a.clone(), a.clone(), a.clone()]);
    assert_eq!(told(Some(20)), [b.clone(), b.clone(), b.clone(), a.clone(), a.clone()]);
    assert_eq!(told(Some(39)), [b.clone(), none(), none(), none(), a.clone()]);
    assert_eq!(told(None), [b, c, none(), none(), a]);
}

#[test]
fn v07_10_unverified_values_stand_apart() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = decider(&store, "t");
    for value in [1, 2, 2] {
        send(&store, &caller, &guess(json!(value)), 5);
    }
    assert_eq!(values(&store, &caller, 9, None), Vec::<Value>::new());
    send(&store, &caller, &record(json!(3), ALWAYS), 6);
    send(&store, &caller, &correct(Some(json!(4)), ALWAYS, 4), 7);
    send(&store, &caller, &guess(json!(5)), 8);
    assert_eq!(values(&store, &caller, 9, None), [json!(4)]);
    let all = claims(&store, &caller, 9, None).remove(0).versions;
    let unverified = all.iter().filter(|version| !version.verified);
    assert_eq!(unverified.map(|v| v.value.clone()).collect::<Vec<_>>(), [1, 2, 2, 5]);
}

#[test]
fn v07_11_recorded_times_rise_when_the_clock_is_set_back() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = decider(&store, "t");
    send(&store, &caller, &record(json!(1), ALWAYS), 1_000);
    for (value, based_on, now) in [(2, 1, 500), (3, 2, 999), (4, 3, 2_000)] {
        send(&store, &caller, &correct(Some(json!(value)), ALWAYS, based_on), now);
    }
    for (known, value) in [(1_000, 1), (1_001, 2), (1_002, 3), (1_999, 3), (2_000, 4)] {
        assert_eq!(values(&store, &caller, 5, Some(known)), [json!(value)], "{known}");
    }
    // Without a known time, all that is stored is known, whatever the clock says.
    assert_eq!(values(&store, &caller, 5, None), [json!(4)]);
}

#[test]
fn v07_12_a_repeated_request_makes_one_change() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = decider(&store, "t");
    let keyed =
        |fact: FactRequest, key: &str| FactRequest { idempotency_key: Some(key.into()), ..fact };
    send(&store, &caller, &record(json!(1), ALWAYS), 10);
    let correction = keyed(correct(Some(json!(2)), ALWAYS, 1), "k");
    let first = store.change_fact(&caller, &correction, || at(20)).unwrap();
    assert!(!first.replayed);
    drop(store);
    let store = open(dir.path());
    let caller = login(&store, "t");
    let again = store.change_fact(&caller, &correction, || at(30)).unwrap();
    assert!(again.replayed);
    assert_eq!(
        (again.claim_id, again.revision, again.recorded_at),
        (first.claim_id, 2, first.recorded_at)
    );
    let changed = keyed(correct(Some(json!(3)), ALWAYS, 1), "k");
    let result = store.change_fact(&caller, &changed, || at(30));
    assert!(matches!(result, Err(StoreError::FactKeyReused)));
    assert_eq!(claims(&store, &caller, 5, None)[0].revision, 2);
}

fn with_fault(dir: &Path, point: FaultPoint, armed: &Arc<AtomicBool>) -> Store {
    let armed = Arc::clone(armed);
    let fault = move |reached| {
        if reached == point && armed.load(Ordering::Relaxed) {
            return Err(StoreError::Inconsistent("injected"));
        }
        Ok(())
    };
    Store::open(dir, Options { fault: Some(Box::new(fault)), ..Options::default() }).unwrap()
}

#[test]
fn v07_13_a_correction_is_there_completely_or_not_at_all() {
    for (point, made) in [(FaultPoint::BeforeCommit, false), (FaultPoint::AfterCommit, true)] {
        let dir = tempfile::tempdir().unwrap();
        let armed = Arc::new(AtomicBool::new(false));
        let store = with_fault(dir.path(), point, &armed);
        let caller = decider(&store, "t");
        send(&store, &caller, &record(json!(1), ALWAYS), 10);
        armed.store(true, Ordering::Relaxed);
        let mut correction = correct(Some(json!(2)), span(5, 9), 1);
        correction.idempotency_key = Some("k".into());
        assert!(store.change_fact(&caller, &correction, || at(20)).is_err());
        drop(store);
        let store = open(dir.path());
        let caller = login(&store, "t");
        let expected = if made { 2 } else { 1 };
        assert_eq!(values(&store, &caller, 6, None), [json!(expected)]);
        assert_eq!(values(&store, &caller, 9, None), [json!(1)]);
        assert_eq!(values(&store, &caller, 6, Some(19)), [json!(1)]);
        assert_eq!(store.newest_change(caller.tenant()).unwrap(), expected);
        let again = store.change_fact(&caller, &correction, || at(30)).unwrap();
        assert_eq!((again.revision, again.replayed), (2, made));
    }
}

#[test]
fn v07_14_sources_that_cannot_be_used_are_refused_alike() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = decider(&store, "t");
    let stranger = decider(&store, "other");
    for action in [Action::Capture, Action::Lookup] {
        store.put_grant(caller.tenant(), &grant("agent:one", OTHER, action)).unwrap();
    }
    let own = store.capture(&caller, &request("own"), || NOW).unwrap().event_id;
    let foreign = store.capture(&stranger, &request("foreign"), || NOW).unwrap().event_id;
    let mut elsewhere = request("elsewhere");
    elsewhere.scope = scope(OTHER);
    let elsewhere = store.capture(&caller, &elsewhere, || NOW).unwrap().event_id;
    let mut fact = record(json!(1), ALWAYS);
    let refusals = [foreign, elsewhere, Uuid::now_v7()].map(|source| {
        fact.sources = vec![own, source];
        store.change_fact(&caller, &fact, || at(10)).unwrap_err().to_string()
    });
    assert!(refusals[0].contains("sources"));
    assert!(refusals.iter().all(|refusal| *refusal == refusals[0]), "{refusals:?}");
    fact.sources = vec![own];
    send(&store, &caller, &fact, 10);
    assert_eq!(claims(&store, &caller, 5, None)[0].versions[0].basis.sources, [own]);
}

#[test]
fn v07_15_without_permission_nothing_is_told_or_changed() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = decider(&store, "t");
    send(&store, &caller, &record(json!(1), ALWAYS), 10);
    let revoke = |action| {
        let mut grant = grant("agent:one", SCOPE, action);
        grant.revoked = true;
        store.put_grant(caller.tenant(), &grant).unwrap();
    };
    let denied = |fact: &FactRequest| {
        let result = store.change_fact(&caller, fact, || at(20));
        assert!(matches!(result, Err(StoreError::Denied)));
    };
    revoke(Action::Decide);
    // Whether it would conflict, be out of date, or be new.
    let mut unknown = record(json!(2), ALWAYS);
    unknown.claim.subject = "unknown".into();
    for fact in [record(json!(2), ALWAYS), correct(None, ALWAYS, 9), unknown] {
        denied(&fact);
    }
    send(&store, &caller, &guess(json!(7)), 20);
    revoke(Action::Assert);
    denied(&guess(json!(8)));
    let mut elsewhere = guess(json!(8));
    elsewhere.scope = scope(OTHER);
    denied(&elsewhere);
    // Another tenant with every permission for a scope of the same name.
    let stranger = decider(&store, "other");
    assert_eq!(claims(&store, &stranger, 5, None), []);
    revoke(Action::Recall);
    for subject in ["launch", "unknown"] {
        let question = Question {
            subject: subject.into(),
            predicate: None,
            qualifiers: [].into(),
            valid_at: None,
            known_at: None,
            limit: 10,
        };
        let result = store.ask(&caller, &scope(SCOPE), &question, || NOW);
        assert!(matches!(result, Err(StoreError::Denied)));
    }
}

#[test]
fn v07_21_a_store_without_facts_gets_them_and_keeps_its_events() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = decider(&store, "t");
    let event = store.capture(&caller, &request("kept"), || NOW).unwrap().event_id;
    drop(store);
    // As phase 4 left it.
    let mut old = database(dir.path());
    old.drop_cf("knowledge").unwrap();
    drop(old);
    for revision in 1..3 {
        let store = open(dir.path());
        let caller = login(&store, "t");
        assert!(store.event(&caller, event, || NOW).unwrap().is_some());
        assert_eq!(send(&store, &caller, &guess(json!(1)), 10), revision);
    }
}

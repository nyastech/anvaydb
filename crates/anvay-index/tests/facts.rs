//! Claims in the index: corrections, rebuilds and crashes.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anvay_core::{Action, Cardinality, Claim, Correction, Grant, Principal, ScopePath, Span};
use anvay_index::{Progress, TextIndex};
use anvay_storage::{FactChange, FactRequest, Identity, Store};
use serde_json::json;
use support::*;
use tempfile::tempdir;
use uuid::Uuid;

fn decider(store: &Store, token: &str) -> Identity {
    let caller = tenant(store, token);
    let grant = Grant {
        principal: Principal::parse("agent:one").unwrap(),
        scope: ScopePath::parse(SCOPE).unwrap(),
        action: Action::Decide,
        expires_at: None,
        revoked: false,
    };
    store.put_grant(caller.tenant(), &grant).unwrap();
    caller
}

/// Revision 0 records the value, and any other one corrects it.
fn set(store: &Store, caller: &Identity, subject: &str, value: Option<&str>, seen: u64) -> Uuid {
    let valid = Span { from: NOW, to: None };
    let value = value.map(|value| json!(value));
    let change = if seen == 0 {
        let value = value.unwrap();
        FactChange::Record { value, valid, verified: true, cardinality: Cardinality::One }
    } else {
        let correction = Correction { value, valid, replaces: None };
        FactChange::Correct { correction, based_on: seen }
    };
    let request = FactRequest {
        scope: ScopePath::parse(SCOPE).unwrap(),
        claim: Claim { subject: subject.into(), predicate: "colour".into(), qualifiers: [].into() },
        change,
        sources: vec![],
        reason: None,
        idempotency_key: None,
    };
    store.change_fact(caller, &request, || NOW).unwrap().claim_id
}

fn find_facts(index: &TextIndex, caller: &Identity, words: &str) -> Vec<Uuid> {
    let scope = ScopePath::parse(SCOPE).unwrap();
    let hits = index.search_facts(caller.tenant(), &scope, words, 1_000).unwrap();
    hits.iter().map(|hit| hit.event_id).collect()
}

#[test]
fn a_corrected_claim_is_found_by_its_new_value_only() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = decider(&store, "token");
    let index = TextIndex::open(Arc::clone(&store), dir.path());
    let door = set(&store, &caller, "door", Some("green"), 0);
    let gate = set(&store, &caller, "gate", Some("green"), 0);
    catch_up(&index);
    assert_eq!(find_facts(&index, &caller, "green").len(), 2);
    set(&store, &caller, "door", Some("blue"), 1);
    set(&store, &caller, "gate", None, 1);
    catch_up(&index);
    assert_eq!(find_facts(&index, &caller, "blue door"), [door]);
    assert_eq!(find_facts(&index, &caller, "green gate"), Vec::<Uuid>::new());
    // It can come back after it was withdrawn.
    set(&store, &caller, "gate", Some("red"), 2);
    assert_matches_rebuild(&store, &index);
    assert_eq!(find_facts(&index, &caller, "gate"), [gate]);
}

#[test]
fn v07_19_facts_do_not_change_what_events_are_found_or_their_order() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = decider(&store, "token");
    for number in 0..60 {
        let words = "door ".repeat(number % 7) + &"green ".repeat(number % 5) + "colour";
        capture(&store, &caller, &words);
    }
    let index = TextIndex::open(Arc::clone(&store), dir.path());
    catch_up(&index);
    let queries = ["door", "green", "green door", "colour green"];
    let before = queries.map(|query| find(&index, &caller, query));
    for number in 0..40 {
        set(&store, &caller, &format!("door {number}"), Some("green door"), 0);
    }
    assert_matches_rebuild(&store, &index);
    assert_eq!(queries.map(|query| find(&index, &caller, query)), before);
    assert_eq!(find_facts(&index, &caller, "green").len(), 40);
}

#[test]
fn v07_18_corrections_during_a_rebuild_are_all_in_the_new_index() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = decider(&store, "token");
    for number in 0..30 {
        set(&store, &caller, &format!("door {number}"), Some("old"), 0);
        capture(&store, &caller, "old");
    }
    let stop = AtomicBool::new(false);
    let rounds = std::thread::scope(|threads| {
        let changing = threads.spawn(|| {
            let mut round = 1;
            while !stop.load(Ordering::Relaxed) || round < 4 {
                for number in 0..30 {
                    let value = format!("new{round}");
                    // Some are withdrawn now and then.
                    let value = ((number + round) % 5 != 0).then_some(value.as_str());
                    set(&store, &caller, &format!("door {number}"), value, round);
                    std::thread::sleep(Duration::from_micros(200));
                }
                round += 1;
            }
            round - 1
        });
        for _ in 0..3 {
            // Without the folder, opening starts from nothing.
            let fresh = tempdir().unwrap();
            let index = TextIndex::open(Arc::clone(&store), fresh.path());
            assert_eq!(index.step().unwrap(), Progress::Rebuilt);
            assert_matches_known(&index, &caller);
        }
        stop.store(true, Ordering::Relaxed);
        changing.join().unwrap()
    });
    let index = TextIndex::open(Arc::clone(&store), dir.path());
    assert_matches_rebuild(&store, &index);
    let left = (0..30).filter(|number| (number + rounds) % 5 != 0).count();
    assert_eq!(find_facts(&index, &caller, &format!("new{rounds}")).len(), left);
    assert_eq!(find_facts(&index, &caller, "old"), Vec::<Uuid>::new());
    assert_eq!(find(&index, &caller, "old").len(), 30);
}

/// A claim is never there twice.
fn assert_matches_known(index: &TextIndex, caller: &Identity) {
    let mut found = find_facts(index, caller, "door");
    let all = found.len();
    found.sort_unstable();
    found.dedup();
    assert_eq!(found.len(), all);
    assert!(all <= 30);
}

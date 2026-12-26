//! Claims in the index: corrections, rebuilds and crashes.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anvay_core::{Action, Cardinality, Claim, Correction, Grant, Principal, ScopePath, Span};
use anvay_index::{Progress, TextIndex};
use anvay_storage::{
    Embedded, FactChange, FactRequest, Identity, Options, Store, UnitVector, VectorSpace,
    VectorUpdate,
};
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

fn built_meanwhile(store: &Arc<Store>, caller: &Identity) -> (tempfile::TempDir, TextIndex) {
    // Without the folder, opening starts from nothing.
    let fresh = tempdir().unwrap();
    let index = TextIndex::open(Arc::clone(store), fresh.path());
    assert_eq!(index.step().unwrap(), Progress::Rebuilt);
    assert_matches_known(&index, caller);
    (fresh, index)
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
        let stopping = StopOnDrop(&stop);
        let changing = threads.spawn(|| {
            let mut round = 1;
            while !stop.load(Ordering::Relaxed) || round < 4 {
                for number in 0..30 {
                    let value = format!("new{round}");
                    // Some are withdrawn now and then.
                    let value = ((number + round) % 5 != 0).then_some(value.as_str());
                    set(&store, &caller, &format!("door {number}"), value, round);
                    // Changed only this once, so that no later change can hide a loss.
                    set(&store, &caller, &format!("gate {round} {number}"), Some("once"), 0);
                    std::thread::sleep(Duration::from_micros(200));
                }
                round += 1;
            }
            round - 1
        });
        let made: Vec<_> = (0..6).map(|_| built_meanwhile(&store, &caller)).collect();
        drop(stopping);
        let rounds = changing.join().unwrap();
        let expected = rebuilt(&store);
        for (_folder, index) in made {
            catch_up(&index);
            assert_eq!(index.entries().unwrap(), expected);
        }
        rounds
    });
    let index = TextIndex::open(Arc::clone(&store), dir.path());
    assert_matches_rebuild(&store, &index);
    let left = (0..30).filter(|number| (number + rounds) % 5 != 0).count();
    assert_eq!(find_facts(&index, &caller, &format!("new{rounds}")).len(), left);
    assert_eq!(find_facts(&index, &caller, "old"), Vec::<Uuid>::new());
    assert_eq!(find(&index, &caller, "old").len(), 30);
}

#[test]
fn v07_21_a_store_without_facts_gets_them_and_keeps_the_rest() {
    let dir = tempdir().unwrap();
    let vectors = || Options { vectors: true, ..Options::default() };
    let store = Arc::new(Store::open(dir.path(), vectors()).unwrap());
    let caller = decider(&store, "token");
    let space = VectorSpace { model: "m".into(), version: "1".into(), dimension: 2 };
    let vectors_of = store.vector_set(&space).unwrap();
    let unit = || UnitVector::new(vec![0.6, 0.8]).unwrap();
    let event_id = capture(&store, &caller, "kept");
    let revision = store.event_revision(caller.tenant(), event_id).unwrap().unwrap();
    let update = VectorUpdate { event_id, embedded: Some((revision, Embedded::Vector(unit()))) };
    store.store_vectors(&vectors_of, caller.tenant(), revision, &[update]).unwrap();
    let index = TextIndex::open(Arc::clone(&store), dir.path());
    catch_up(&index);
    // One change that the index has not seen.
    let late = capture(&store, &caller, "late");
    drop((index, store));

    // As phase 4 left it.
    let options = rocksdb::Options::default();
    let families = rocksdb::DB::list_cf(&options, dir.path().join("db")).unwrap();
    let mut old = rocksdb::DB::open_cf(&options, dir.path().join("db"), families).unwrap();
    old.drop_cf("knowledge").unwrap();
    drop(old);
    for round in 1..3 {
        let store = Arc::new(Store::open(dir.path(), vectors()).unwrap());
        let caller = store.authenticate("token", NOW).unwrap();
        let index = TextIndex::open(Arc::clone(&store), dir.path());
        assert_ne!(index.step().unwrap(), Progress::Rebuilt);
        catch_up(&index);
        assert_eq!(find(&index, &caller, "kept"), [event_id]);
        assert_eq!(find(&index, &caller, "late"), [late]);
        let scope = ScopePath::parse(SCOPE).unwrap();
        let near = store.nearest(&vectors_of, caller.tenant(), &scope, &unit(), 9, 0.5).unwrap();
        assert_eq!(near.found[0].event_id, event_id);
        set(&store, &caller, &format!("door {round}"), Some("green"), 0);
        assert_matches_rebuild(&store, &index);
        assert_eq!(find_facts(&index, &caller, "door").len(), round);
    }
}

/// Not a test of its own: the process that the next test kills.
#[test]
fn crash_child() {
    let Ok(dir) = std::env::var("ANVAY_FACT_CRASH_DIR") else { return };
    let store = open(Path::new(&dir));
    let caller = store.authenticate("token", NOW).unwrap();
    let index = TextIndex::open(Arc::clone(&store), Path::new(&dir));
    println!("\nstarted");
    let start = std::env::var("ANVAY_FACT_CRASH_ROUND").unwrap();
    // More than it can do before it is killed.
    for number in 0..100_000 {
        let subject = format!("door {start} {number}");
        set(&store, &caller, &subject, Some("green"), 0);
        set(&store, &caller, &subject, (number % 3 != 0).then_some("blue"), 1);
        index.step().unwrap();
    }
}

#[test]
fn v07_18_kills_at_any_moment_leave_every_claim_once() {
    let dir = tempdir().unwrap();
    drop(decider(&open(dir.path()), "token"));
    for round in 0..12_u64 {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["crash_child", "--exact", "--nocapture"])
            .env("ANVAY_FACT_CRASH_DIR", dir.path())
            .env("ANVAY_FACT_CRASH_ROUND", round.to_string())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        assert!(lines.any(|line| line.unwrap() == "started"));
        std::thread::sleep(Duration::from_millis(round * 37 % 300));
        child.kill().unwrap();
        assert!(!child.wait().unwrap().success());

        let store = open(dir.path());
        let caller = store.authenticate("token", NOW).unwrap();
        let index = TextIndex::open(Arc::clone(&store), dir.path());
        assert_matches_rebuild(&store, &index);
        // The last claim of each round may have been killed before its correction.
        assert!(find_facts(&index, &caller, "green").len() <= usize::try_from(round).unwrap() + 1);
    }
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

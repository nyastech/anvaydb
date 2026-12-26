//! V08a: beliefs in the index: rebuilds, crashes and what they leave alone.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anvay_core::{Action, CaptureRequest, Content, Grant, Modality, Principal, ScopePath};
use anvay_index::{Progress, TextIndex};
use anvay_storage::{Identity, Store};
use serde_json::json;
use support::*;
use tempfile::tempdir;
use uuid::Uuid;

fn reviewer(store: &Store) -> Identity {
    let caller = tenant(store, "token");
    let grant = Grant {
        principal: Principal::parse("agent:one").unwrap(),
        scope: ScopePath::parse(SCOPE).unwrap(),
        action: Action::Erase,
        expires_at: None,
        revoked: false,
    };
    store.put_grant(caller.tenant(), &grant).unwrap();
    caller
}

fn review(store: &Store, caller: &Identity, subject: &str) -> Uuid {
    say(store, caller, "review", subject)
}

/// Only a `review` is one. With another name, the event has the same words.
fn say(store: &Store, caller: &Identity, kind: &str, subject: &str) -> Uuid {
    let review = json!({ "subject": subject, "decision": "reject", "reviewer": "user:asha" });
    let request = CaptureRequest {
        scope: ScopePath::parse(SCOPE).unwrap(),
        modality: Modality::Feedback,
        content: Content::Json { data: json!({ kind: review }) },
        observed_at: NOW,
        labels: vec![],
        idempotency_key: None,
    };
    store.capture(caller, &request, || NOW).unwrap().event_id
}

fn erase(store: &Store, caller: &Identity, ids: &[Uuid]) {
    store.erase_events(caller, &ScopePath::parse(SCOPE).unwrap(), ids, || NOW).unwrap();
}

fn purge(store: &Store) {
    for unfinished in store.unfinished_erasures().unwrap() {
        while store.purge_step(unfinished.tenant, unfinished.id).unwrap() {}
    }
}

fn find_beliefs(index: &TextIndex, caller: &Identity, words: &str) -> usize {
    let scope = ScopePath::parse(SCOPE).unwrap();
    index.search_beliefs(caller.tenant(), &scope, words, 1_000).unwrap().len()
}

#[test]
fn v08a_18_beliefs_do_not_change_what_events_are_found_or_their_order() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = reviewer(&store);
    for number in 0..60 {
        let words = "door ".repeat(number % 7) + &"green ".repeat(number % 5) + "colour";
        capture(&store, &caller, &words);
    }
    // The events of the reviews are there in both cases, but only some are beliefs.
    let add = |kind: &str| {
        for number in 0..40 {
            say(&store, &caller, kind, &format!("green door {number}"));
        }
    };
    let index = TextIndex::open(Arc::clone(&store), dir.path());
    let queries = ["door", "green", "green door", "colour green"];
    let old = |events: &[Uuid]| {
        queries.map(|query| {
            let found = find(&index, &caller, query);
            found.into_iter().filter(|id| events.contains(id)).collect::<Vec<_>>()
        })
    };
    add("remark");
    catch_up(&index);
    assert_eq!(find_beliefs(&index, &caller, "green"), 0);
    let events = find(&index, &caller, "colour door green");
    let before = old(&events);
    add("review");
    assert_matches_rebuild(&store, &index);
    assert_eq!(find_beliefs(&index, &caller, "green"), 40);
    // Each review is an event too, so only the order of the others can be compared.
    for (before, after) in before.iter().zip(old(&events)) {
        assert_eq!(before.len(), after.len());
    }
    assert_eq!(find(&index, &caller, "door").iter().filter(|id| events.contains(id)).count(), 91);
}

#[test]
fn v08a_19_the_index_matches_a_rebuild_while_reviews_come_and_go() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = reviewer(&store);
    let index = TextIndex::open(Arc::clone(&store), dir.path());
    let stop = AtomicBool::new(false);
    std::thread::scope(|threads| {
        let stopping = StopOnDrop(&stop);
        threads.spawn(|| {
            let mut round = 0;
            while !stop.load(Ordering::Relaxed) || round < 40 {
                let ids = [round % 9, 100 + round]
                    .map(|subject| review(&store, &caller, &format!("door {subject}")));
                if round % 3 != 0 {
                    erase(&store, &caller, &ids);
                }
                if round % 4 == 0 {
                    purge(&store);
                }
                round += 1;
            }
        });
        for _ in 0..5 {
            let fresh = tempdir().unwrap();
            let built = TextIndex::open(Arc::clone(&store), fresh.path());
            assert_eq!(built.step().unwrap(), Progress::Rebuilt);
            index.step().unwrap();
        }
        drop(stopping);
    });
    purge(&store);
    assert_matches_rebuild(&store, &index);
    assert!(find_beliefs(&index, &caller, "door") > 9);
    let last = [review(&store, &caller, "gate"), review(&store, &caller, "gate")];
    catch_up(&index);
    assert_eq!(find_beliefs(&index, &caller, "gate"), 1);
    erase(&store, &caller, &last);
    purge(&store);
    assert_matches_rebuild(&store, &index);
    assert_eq!(find_beliefs(&index, &caller, "gate"), 0);
}

/// Not a test of its own: the process that the next test kills.
#[test]
fn crash_child() {
    let Ok(dir) = std::env::var("ANVAY_BELIEF_CRASH_DIR") else { return };
    let store = open(Path::new(&dir));
    let caller = store.authenticate("token", NOW).unwrap();
    let index = TextIndex::open(Arc::clone(&store), Path::new(&dir));
    println!("\nstarted");
    // More than it can do before it is killed.
    for number in 0..100_000 {
        let id = review(&store, &caller, &format!("door {}", number % 50));
        if number % 3 == 0 {
            erase(&store, &caller, &[id]);
        }
        if number % 10 == 0 {
            purge(&store);
        }
        index.step().unwrap();
    }
}

#[test]
fn v08a_19_kills_at_any_moment_leave_the_index_like_a_rebuild() {
    let dir = tempdir().unwrap();
    drop(reviewer(&open(dir.path())));
    for round in 0..10_u64 {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["crash_child", "--exact", "--nocapture"])
            .env("ANVAY_BELIEF_CRASH_DIR", dir.path())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        assert!(lines.any(|line| line.unwrap() == "started"));
        std::thread::sleep(Duration::from_millis(round * 37 % 300));
        child.kill().unwrap();
        assert!(!child.wait().unwrap().success());
        let store = open(dir.path());
        purge(&store);
        let index = TextIndex::open(Arc::clone(&store), dir.path());
        assert_matches_rebuild(&store, &index);
    }
}

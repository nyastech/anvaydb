//! V08a: how reviews become votes, and what erasing them leaves.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use anvay_core::{Decision, Principal};
use anvay_storage::{FaultPoint, Options, Store, StoreError};
use serde_json::{Value, json};
use support::erasures::{erase, purge, rewrite};
use support::facts::scope;
use support::reviews::{agent, belief, rejection, review_request, send_review, tally, topic, with};
use support::{NOW, SCOPE, database, open};

#[test]
fn v08a_01_02_copies_are_one_vote_and_another_reviewer_is_a_second() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = agent(&store);
    let mut sources: Vec<_> = [json!({}), json!({ "reason": "HR only" }), json!({ "id": "r1" })]
        .map(|changes| send_review(&store, &caller, &with(rejection(), changes)))
        .into();
    sources.reverse();
    let found = belief(&store, &caller, &rejection()).unwrap();
    assert_eq!((found.reviewers(Decision::Reject), found.decision()), (1, Some(Decision::Reject)));
    assert_eq!(found.sources(Decision::Reject).collect::<Vec<_>>(), sources);
    assert_eq!(found.votes[0].captured_by, Principal::parse("agent:one").unwrap());
    let ben = with(rejection(), json!({ "reviewer": "user:ben", "decision": "approve" }));
    send_review(&store, &caller, &ben);
    let found = belief(&store, &caller, &rejection()).unwrap();
    assert_eq!((found.votes.len(), found.decision()), (4, None));
    assert_eq!(tally(&store, &caller, &rejection()), (1, 1));
}

#[test]
fn v08a_03_only_the_latest_decision_of_a_reviewer_counts_in_any_order() {
    let later =
        with(rejection(), json!({ "decision": "approve", "decided_at": "2026-01-09T00:00:00Z" }));
    for order in [[&rejection(), &later], [&later, &rejection()]] {
        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path());
        let caller = agent(&store);
        for review in order {
            send_review(&store, &caller, review);
        }
        assert_eq!(tally(&store, &caller, &rejection()), (1, 0));
        let found = belief(&store, &caller, &rejection()).unwrap();
        assert_eq!(found.votes.iter().filter(|vote| vote.counts).count(), 1);
    }
}

#[test]
fn v08a_04_a_review_moves_to_a_narrower_campaign_by_its_id() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = agent(&store);
    let wide = with(rejection(), json!({ "id": "r1", "campaign": { "country": "US" } }));
    let narrow = with(rejection(), json!({ "id": "r1", "decided_at": "2026-01-06T00:00:00Z" }));
    send_review(&store, &caller, &wide);
    // The same ID of someone else is another review.
    send_review(&store, &caller, &with(wide.clone(), json!({ "reviewer": "user:ben" })));
    assert_eq!(tally(&store, &caller, &wide), (0, 2));
    let moved = send_review(&store, &caller, &narrow);
    assert_eq!((tally(&store, &caller, &wide), tally(&store, &caller, &narrow)), ((0, 1), (0, 1)));
    // An erasure of the narrow one does not widen it again.
    erase(&store, &caller, &[moved]);
    for _ in 0..2 {
        assert_eq!(tally(&store, &caller, &wide), (0, 1));
        assert_eq!(belief(&store, &caller, &narrow), None);
        purge(&store);
    }
}

#[test]
fn v08a_06_a_copy_keeps_the_vote_and_without_any_the_names_are_gone_from_all_files() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = agent(&store);
    let secret = with(rejection(), json!({ "subject": "q4zk9 vendor", "reviewer": "user:x7wq2" }));
    let copies: Vec<_> = (0..3).map(|_| send_review(&store, &caller, &secret)).collect();
    let belief_id = topic(&secret).id(&scope(SCOPE));
    erase(&store, &caller, &copies[..1]);
    assert_eq!(tally(&store, &caller, &secret), (0, 1));
    purge(&store);
    assert_eq!(belief(&store, &caller, &secret).unwrap().votes.len(), 2);
    let before = store.newest_change(caller.tenant()).unwrap();
    assert!(!store.beliefs_changed_after(caller.tenant(), &scope(SCOPE), before).unwrap());
    erase(&store, &caller, &copies[1..]);
    assert_eq!(belief(&store, &caller, &secret), None);
    purge(&store);
    assert!(store.beliefs_changed_after(caller.tenant(), &scope(SCOPE), before).unwrap());
    assert!(store.belief_to_index(caller.tenant(), belief_id).unwrap().is_none());
    assert!(rewrite(&store).unwrap());
    for file in std::fs::read_dir(dir.path().join("db")).unwrap() {
        let bytes = std::fs::read(file.unwrap().path()).unwrap();
        for word in ["q4zk9", "x7wq2"] {
            assert!(!bytes.windows(word.len()).any(|part| part == word.as_bytes()), "{word}");
        }
    }
}

#[test]
fn v08a_07_an_erased_decision_keeps_out_what_it_had_replaced_but_nothing_newer() {
    for purged_first in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path());
        let caller = agent(&store);
        send_review(&store, &caller, &rejection());
        let later = json!({ "decision": "approve", "decided_at": "2026-01-09T00:00:00Z" });
        let later = send_review(&store, &caller, &with(rejection(), later));
        erase(&store, &caller, &[later]);
        assert_eq!(tally(&store, &caller, &rejection()), (0, 0));
        if purged_first {
            purge(&store);
        }
        assert_eq!(tally(&store, &caller, &rejection()), (0, 0));
        // It does not matter when the purge happens.
        send_review(&store, &caller, &rejection());
        assert_eq!(tally(&store, &caller, &rejection()), (0, 1));
        purge(&store);
        assert_eq!(tally(&store, &caller, &rejection()), (0, 1));
    }
}

#[test]
fn v08a_09_after_a_crash_there_is_an_event_with_its_vote_or_neither() {
    for (point, code) in [(FaultPoint::BeforeCommit, 1), (FaultPoint::AfterCommit, 2)] {
        let dir = tempfile::tempdir().unwrap();
        let armed = Arc::new(AtomicU8::new(0));
        let fault = Arc::clone(&armed);
        let options = Options {
            fault: Some(Box::new(move |at| {
                let now = if at == FaultPoint::BeforeCommit { 1 } else { 2 };
                if fault.load(Ordering::Relaxed) == now {
                    return Err(StoreError::Inconsistent("a crash"));
                }
                Ok(())
            })),
            ..Options::default()
        };
        let store = Store::open(dir.path(), options).unwrap();
        let caller = agent(&store);
        armed.store(code, Ordering::Relaxed);
        let request = review_request(&rejection(), Some("k"));
        assert!(store.capture(&caller, &request, || NOW).is_err());
        drop(store);
        let store = open(dir.path());
        let stored = store.record_counts(caller.tenant()).unwrap().events;
        assert_eq!(stored, usize::from(point == FaultPoint::AfterCommit));
        assert_eq!(tally(&store, &caller, &rejection()), (0, u32::try_from(stored).unwrap()));
        store.capture(&caller, &request, || NOW).unwrap();
        assert_eq!(belief(&store, &caller, &rejection()).unwrap().votes.len(), 1);
    }
}

#[test]
fn v08a_10_a_review_that_cannot_count_is_stored_all_the_same() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = agent(&store);
    for changes in [json!({ "reviewer": null }), json!({ "campain": {} })] {
        let event_id = send_review(&store, &caller, &with(rejection(), changes));
        assert!(store.event(&caller, event_id, || NOW).unwrap().is_some());
    }
    assert_eq!(belief(&store, &caller, &rejection()), None);
}

#[test]
fn v08a_20_reviews_of_an_earlier_version_get_their_votes_even_if_that_is_interrupted() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = agent(&store);
    let ben = with(rejection(), json!({ "reviewer": "user:ben" }));
    let other = with(rejection(), json!({ "subject": "forums" }));
    let ids = [&rejection(), &ben, &other].map(|review| send_review(&store, &caller, review));
    let later = json!({ "decision": "approve", "decided_at": "2026-01-09T00:00:00Z" });
    let later = send_review(&store, &caller, &with(rejection(), later));
    let before = store.newest_change(caller.tenant()).unwrap();
    drop(store);
    let make_old = |keep_votes: bool| {
        let mut database = database(dir.path());
        database.delete_cf(database.cf_handle("meta").unwrap(), b"votes_listed").unwrap();
        if !keep_votes {
            database.drop_cf("beliefs").unwrap();
        }
    };
    make_old(false);
    let store = open(dir.path());
    assert_eq!(tally(&store, &caller, &rejection()), (1, 1));
    assert_eq!(tally(&store, &caller, &other), (0, 1));
    assert_eq!(store.belief_ids_after(caller.tenant(), None, 9).unwrap().len(), 2);
    // One change for each belief, so that the index learns of them.
    let after = store.newest_change(caller.tenant()).unwrap();
    assert_eq!(after - before, 2);
    store.changes_after(caller.tenant(), 0, 100).unwrap();
    erase(&store, &caller, &[later]);
    purge(&store);
    assert_eq!(tally(&store, &caller, &rejection()), (0, 1));
    drop(store);
    // As if the first start had ended before it was done.
    make_old(true);
    let store = open(dir.path());
    assert_eq!(tally(&store, &caller, &rejection()), (0, 1), "the replaced one stays replaced");
    assert_eq!(belief(&store, &caller, &other).unwrap().votes[0].event_id, ids[2]);
}

#[test]
fn v08a_21_a_damaged_vote_does_not_hide_the_others() {
    const VOTE: u8 = 33;
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = agent(&store);
    let damaged = send_review(&store, &caller, &rejection());
    send_review(&store, &caller, &with(rejection(), json!({ "reviewer": "user:ben" })));
    drop(store);
    {
        let database = database(dir.path());
        let beliefs = database.cf_handle("beliefs").unwrap();
        let entries = database.iterator_cf(beliefs, rocksdb::IteratorMode::Start);
        let (key, _) = entries
            .map(Result::unwrap)
            .find(|(key, _)| key[0] == VOTE && key.ends_with(damaged.as_bytes()))
            .unwrap();
        database.put_cf(beliefs, key, b"\x01{").unwrap();
    }
    let store = open(dir.path());
    let found = belief(&store, &caller, &rejection()).unwrap();
    assert_eq!((found.reviewers(Decision::Reject), found.unreadable), (1, true));
    erase(&store, &caller, &[damaged]);
    purge(&store);
    let found = belief(&store, &caller, &rejection()).unwrap();
    assert_eq!((found.reviewers(Decision::Reject), found.unreadable), (1, false));
}

#[test]
fn v08a_22_of_very_many_reviews_the_newest_count_and_the_answer_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = agent(&store);
    let by = |number: usize| json!({ "reviewer": format!("user:{number}") });
    for number in 0..1_000 {
        send_review(&store, &caller, &with(rejection(), by(number)));
    }
    let found = belief(&store, &caller, &rejection()).unwrap();
    assert_eq!((found.reviewers(Decision::Reject), found.more), (1_000, false));
    send_review(&store, &caller, &with(rejection(), by(1_000)));
    let found = belief(&store, &caller, &rejection()).unwrap();
    assert_eq!((found.reviewers(Decision::Reject), found.more), (1_000, true));
    assert_eq!(found.votes[0].reviewer.as_str(), "user:1000");
}

#[test]
fn v08a_04_22_a_vote_whose_replacement_was_not_looked_for_does_not_count() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = agent(&store);
    let in_thread = |id: &str, more: Value| {
        let review = with(rejection(), json!({ "id": id, "reviewer": format!("user:{id}") }));
        with(review, more)
    };
    let narrower = |day: usize| {
        let decided = format!("2026-01-{:02}T00:00:00Z", 6 + day);
        json!({ "campaign": { "number": "one" }, "decided_at": decided })
    };
    // Its author moved this one to another campaign later.
    send_review(&store, &caller, &in_thread("moved", json!({})));
    send_review(&store, &caller, &in_thread("moved", narrower(1)));
    let mut others = Vec::new();
    for thread in 0..2 {
        let id = format!("long{thread}");
        others.push(send_review(&store, &caller, &in_thread(&id, json!({}))));
        for _ in 0..600 {
            others.push(send_review(&store, &caller, &in_thread(&id, narrower(2))));
        }
    }
    let found = belief(&store, &caller, &rejection()).unwrap();
    assert_eq!((found.reviewers(Decision::Reject), found.more), (0, true));
    // Those that are erased take no place, also before their purge.
    erase(&store, &caller, &others);
    for _ in 0..2 {
        let found = belief(&store, &caller, &rejection()).unwrap();
        assert_eq!((found.votes.len(), found.votes[0].counts, found.more), (1, false, false));
        purge(&store);
    }
}

//! V08a: votes and policies through erasures that crash, and past damaged records.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anvay_core::{Action, CaptureRequest, Content, Decision};
use anvay_storage::{Identity, Options, Store, StoreError};
use rocksdb::IteratorMode;
use serde_json::{Value, json};
use support::erasures::{erase, left_in_files, purge, rewrite};
use support::facts::scope;
use support::reviews::{
    agent, belief, person, promotion, rejection, review_request, send_review, tally, topic, with,
};
use support::{NOW, SCOPE, database, grant, open, request};
use uuid::Uuid;

const VOTE: u8 = 33;
const THREAD: u8 = 35;
const PROMOTION: u8 = 38;
const ERASURE: u8 = 25;

type Entry = (Box<[u8]>, Box<[u8]>);

/// Damages all records of one kind whose key ends like this. Returns what they were.
fn damage(dir: &Path, family: &str, kind: u8, end: &[u8]) -> Vec<Entry> {
    let database = database(dir);
    let family = database.cf_handle(family).unwrap();
    let entries = database.iterator_cf(family, IteratorMode::Start).map(Result::unwrap);
    let found: Vec<_> = entries.filter(|(key, _)| key[0] == kind && key.ends_with(end)).collect();
    assert_ne!(found, []);
    for (key, _) in &found {
        database.put_cf(family, key, b"\x01{").unwrap();
    }
    found
}

fn failing_after(commits: usize) -> Options {
    let count = Arc::new(AtomicUsize::new(0));
    let fault = move |_| {
        if count.fetch_add(1, Ordering::Relaxed) >= commits {
            return Err(StoreError::Inconsistent("the power is gone"));
        }
        Ok(())
    };
    Options { fault: Some(Box::new(fault)), ..Options::default() }
}

fn finish(store: &Store) -> Result<(), StoreError> {
    for unfinished in store.unfinished_erasures()? {
        while store.purge_step(unfinished.tenant, unfinished.id)? {}
    }
    let purged = store.unfinished_erasures()?;
    if !purged.is_empty() {
        assert!(rewrite(store)?);
    }
    store.complete_erasures(&purged, || NOW)
}

#[test]
fn v08a_06_a_crash_at_any_write_of_an_erasure_leaves_no_name_in_a_file() {
    crash_at_every_write(false);
}

#[test]
fn v08a_14_a_crash_at_any_write_of_an_erasure_leaves_no_policy_or_link_in_a_file() {
    crash_at_every_write(true);
}

fn crash_at_every_write(with_policy: bool) {
    let secret = with(rejection(), json!({ "subject": "q4zk9 vendor", "reviewer": "user:x7wq2" }));
    for commits in 0..100 {
        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path());
        let caller = agent(&store);
        let lena = person(&store, &caller);
        // So few are purged in one step, and more could tell a later step what to rewrite.
        let count = if with_policy { 70 } else { 3 };
        let reviews: Vec<_> = (0..count).map(|_| send_review(&store, &caller, &secret)).collect();
        let belief_id = topic(&secret).id(&scope(SCOPE));
        let promote = || store.promote(&lena, &promotion(belief_id), || NOW).unwrap().event_id;
        // Without one, nothing but the votes tells which files to rewrite.
        let policy = if with_policy { promote() } else { Uuid::nil() };
        // Opening it again writes what is in the log to other files.
        drop(store);
        let store = Store::open(dir.path(), failing_after(commits)).unwrap();
        let sent = store.erase_events(&caller, &scope(SCOPE), &reviews, || NOW).is_ok();
        let ended = sent && finish(&store).is_ok();
        drop(store);
        let store = open(dir.path());
        if store.event(&caller, reviews[0], || NOW).unwrap().is_some() {
            assert!(!sent);
            assert_eq!(tally(&store, &caller, &secret), (0, 1));
            continue;
        }
        assert_eq!(belief(&store, &caller, &secret), None);
        finish(&store).unwrap();
        assert!(store.event(&lena, policy, || NOW).unwrap().is_none());
        // The keys of the promotion hold these IDs one after the other.
        let link = [reviews[0].as_bytes().as_slice(), policy.as_bytes()].concat();
        let words: [&[u8]; 3] = [b"q4zk9", b"x7wq2", &link];
        assert_eq!(left_in_files(dir.path(), &words), Vec::<String>::new(), "{commits}");
        if ended {
            assert!(commits > 3);
            return;
        }
    }
    unreachable!("it never ended");
}

#[test]
fn v08a_22_erased_reviews_and_events_take_no_place_of_those_that_are_left() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = agent(&store);
    let labelled =
        CaptureRequest { labels: vec!["run:1".into()], ..review_request(&rejection(), None) };
    let send = || store.capture(&caller, &labelled, || NOW).unwrap().event_id;
    let ids: Vec<Uuid> = (0..1_010).map(|_| send()).collect();
    let episode = || store.episode(&caller, &scope(SCOPE), "run:1", 8, || NOW).unwrap();
    assert!(episode().unwrap().more);
    // The newest votes are read first, and the oldest events of an episode.
    erase(&store, &caller, &ids[..5]);
    erase(&store, &caller, &ids[10..]);
    for _ in 0..2 {
        let found = belief(&store, &caller, &rejection()).unwrap();
        assert_eq!((found.votes.len(), found.more), (5, false));
        let found = episode().unwrap();
        assert_eq!((found.count, found.more, found.events[0].event_id), (5, false, ids[5]));
        purge(&store);
    }
}

#[test]
fn v08a_21_damaged_records_do_not_keep_an_erasure_from_its_end() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = agent(&store);
    let lena = person(&store, &caller);
    let threaded = with(rejection(), json!({ "id": "r1" }));
    let reviews = [&threaded, &threaded].map(|review| send_review(&store, &caller, review));
    let belief_id = topic(&threaded).id(&scope(SCOPE));
    let policy = store.promote(&lena, &promotion(belief_id), || NOW).unwrap().event_id;
    drop(store);
    damage(dir.path(), "beliefs", PROMOTION, policy.as_bytes());
    damage(dir.path(), "beliefs", THREAD, reviews[1].as_bytes());
    damage(dir.path(), "beliefs", VOTE, reviews[1].as_bytes());
    let store = open(dir.path());
    erase(&store, &caller, &reviews[..1]);
    // Better no policy than one that nothing may support.
    assert!(store.event(&lena, policy, || NOW).unwrap().is_none());
    finish(&store).unwrap();
    assert_eq!(store.unfinished_erasures().unwrap(), []);
    let found = belief(&store, &caller, &threaded).unwrap();
    assert_eq!((found.votes.len(), found.unreadable), (0, true));
    erase(&store, &caller, &reviews[1..]);
    // Not its names either, also before the purge.
    assert_eq!(belief(&store, &caller, &threaded), None);
    finish(&store).unwrap();
    assert_eq!(belief(&store, &caller, &threaded), None);
}

#[test]
fn v08a_21_a_damaged_erasure_keeps_what_it_hides_hidden_and_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = agent(&store);
    send_review(&store, &caller, &rejection());
    let later = json!({ "decision": "approve", "decided_at": "2026-01-09T00:00:00Z" });
    let later = send_review(&store, &caller, &with(rejection(), later));
    send_review(&store, &caller, &with(rejection(), json!({ "reviewer": "user:ben" })));
    let id = *erase(&store, &caller, &[later]).erasures.first().unwrap();
    drop(store);
    damage(dir.path(), "erasures", ERASURE, id.as_bytes());
    let store = open(dir.path());
    // Asha's first decision does not come back.
    assert_eq!(tally(&store, &caller, &rejection()), (0, 1));
}

/// Changes one byte next to this text in the file that has it.
fn damage_block(dir: &Path, text: &[u8]) {
    for entry in std::fs::read_dir(dir.join("db")).unwrap() {
        let path = entry.unwrap().path();
        let mut bytes = std::fs::read(&path).unwrap();
        let place = bytes.windows(text.len()).position(|part| part == text);
        if let Some(place) = place.filter(|_| path.extension().is_some_and(|end| end == "sst")) {
            bytes[place] ^= 1;
            std::fs::write(&path, bytes).unwrap();
            return;
        }
    }
    unreachable!("no file has the text");
}

#[test]
fn v08a_20_after_an_upgrade_that_cannot_read_all_answers_say_so() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = agent(&store);
    send_review(&store, &caller, &rejection());
    // The first one fills the block of the review, so that the second has its own.
    for word in ["first", "k5vq"] {
        let text = format!("{word} {}", "z".repeat(20_000));
        let filler = CaptureRequest {
            content: Content::Text { text },
            idempotency_key: None,
            ..request(word)
        };
        store.capture(&caller, &filler, || NOW).unwrap();
    }
    send_review(&store, &caller, &with(rejection(), json!({ "reviewer": "user:ben" })));
    assert!(!belief(&store, &caller, &rejection()).unwrap().unreadable);
    drop(store);
    let mut old = database(dir.path());
    old.delete_cf(old.cf_handle("meta").unwrap(), b"votes_listed").unwrap();
    old.drop_cf("beliefs").unwrap();
    drop(old);
    damage_block(dir.path(), b"k5vq");
    let store = open(dir.path());
    let found = belief(&store, &caller, &rejection()).unwrap();
    assert_eq!((found.reviewers(Decision::Reject), found.unreadable), (1, true));
    let hits = [(found.belief_id, store.newest_change(caller.tenant()).unwrap())];
    let campaign = topic(&rejection()).campaign;
    let recalled =
        store.recall_beliefs(&caller, &scope(SCOPE), hits, &campaign, || NOW, |_| true).unwrap();
    assert!(recalled.unreadable);
}

#[test]
fn v08a_20_a_damaged_old_event_is_told_only_in_its_own_scope() {
    const EVENT: u8 = 5;
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = agent(&store);
    let other = format!("{SCOPE}/user:a");
    for action in [Action::Capture, Action::Recall] {
        store.put_grant(caller.tenant(), &grant("agent:one", &other, action)).unwrap();
    }
    send_review(&store, &caller, &rejection());
    let there = CaptureRequest { scope: scope(&other), ..review_request(&rejection(), None) };
    store.capture(&caller, &there, || NOW).unwrap();
    let ben = with(rejection(), json!({ "reviewer": "user:ben" }));
    send_review(&store, &caller, &ben);
    let last = store.newest_change(caller.tenant()).unwrap();
    drop(store);
    let intact = damage(dir.path(), "events", EVENT, &last.to_be_bytes());
    let mut old = database(dir.path());
    old.delete_cf(old.cf_handle("meta").unwrap(), b"votes_listed").unwrap();
    old.drop_cf("beliefs").unwrap();
    drop(old);
    for _ in 0..2 {
        let store = open(dir.path());
        let found = |name: &str| {
            let belief_id = topic(&rejection()).id(&scope(name));
            store.belief(&caller, belief_id, || NOW).unwrap().unwrap()
        };
        let (here, there) = (found(SCOPE), found(&other));
        assert_eq!((here.reviewers(Decision::Reject), here.unreadable), (1, true));
        assert_eq!((there.reviewers(Decision::Reject), there.unreadable), (1, false));
    }
    // Once the event is restored, its review counts and nothing is missing.
    restore(dir.path(), "events", intact);
    for _ in 0..2 {
        let found = belief(&open(dir.path()), &caller, &rejection()).unwrap();
        assert_eq!((found.reviewers(Decision::Reject), found.unreadable), (2, false));
    }
}

#[test]
fn v08a_07_21_a_damaged_replacement_still_keeps_out_what_it_had_replaced() {
    // It is the vote itself that is damaged, or its place in the thread, or both.
    for kinds in [&[VOTE][..], &[THREAD], &[VOTE, THREAD]] {
        for moved in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let store = open(dir.path());
            let caller = agent(&store);
            let first = with(rejection(), json!({ "id": "r1" }));
            send_review(&store, &caller, &first);
            let later = if moved {
                json!({ "campaign": { "number": "one" }, "decided_at": "2026-01-09T00:00:00Z" })
            } else {
                json!({ "decision": "approve", "decided_at": "2026-01-09T00:00:00Z" })
            };
            let later = send_review(&store, &caller, &with(first.clone(), later));
            drop(store);
            for kind in kinds {
                damage(dir.path(), "beliefs", *kind, later.as_bytes());
            }
            let store = open(dir.path());
            erase(&store, &caller, &[later]);
            let hidden = belief(&store, &caller, &first).unwrap();
            assert!(hidden.unreadable || hidden.reviewers(Decision::Reject) == 0);
            finish(&store).unwrap();
            let found = belief(&store, &caller, &first).unwrap();
            assert_eq!((found.reviewers(Decision::Reject), found.unreadable), (0, false));
        }
    }
}

/// Puts back what [`damage`] has damaged.
fn restore(dir: &Path, family: &str, intact: Vec<Entry>) {
    let database = database(dir);
    for (key, value) in intact {
        database.put_cf(database.cf_handle(family).unwrap(), key, value).unwrap();
    }
}

/// A store of an earlier version in which the first of two reviews is damaged. Also returns
/// the second review, a remark of a run, and what was damaged.
fn upgraded(dir: &Path, later: Value) -> (Identity, [Uuid; 2], Vec<Entry>) {
    const EVENT: u8 = 5;
    let store = open(dir);
    let caller = agent(&store);
    send_review(&store, &caller, &rejection());
    // It takes two changes, of which the second adds the belief.
    let first = store.newest_change(caller.tenant()).unwrap() - 1;
    let later = send_review(&store, &caller, &with(rejection(), later));
    let remark = CaptureRequest { labels: vec!["run:1".into()], ..request("remark") };
    let remark = store.capture(&caller, &remark, || NOW).unwrap().event_id;
    drop(store);
    let event = damage(dir, "events", EVENT, &first.to_be_bytes());
    let mut old = database(dir);
    old.delete_cf(old.cf_handle("meta").unwrap(), b"votes_listed").unwrap();
    old.drop_cf("beliefs").unwrap();
    (caller, [later, remark], event)
}

#[test]
fn v08a_07_20_a_review_restored_after_its_replacement_was_erased_does_not_count() {
    // The record of the erasure may be damaged for a while.
    for damaged in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let later = json!({ "decision": "approve", "decided_at": "2026-01-09T00:00:00Z" });
        let (caller, [later, _], event) = upgraded(dir.path(), later);
        let store = open(dir.path());
        assert_eq!(tally(&store, &caller, &rejection()), (1, 0));
        let id = *erase(&store, &caller, &[later]).erasures.first().unwrap();
        finish(&store).unwrap();
        drop(store);
        restore(dir.path(), "events", event);
        if damaged {
            let record = damage(dir.path(), "erasures", ERASURE, id.as_bytes());
            // Until it is known what was erased, the review waits.
            assert_eq!(belief(&open(dir.path()), &caller, &rejection()), None);
            restore(dir.path(), "erasures", record);
        }
        let store = open(dir.path());
        let found = belief(&store, &caller, &rejection()).unwrap();
        assert_eq!((found.votes.len(), found.votes[0].counts), (1, false));
        assert!(!found.unreadable);
        // Nothing keeps out what is sent after the erasure.
        send_review(&store, &caller, &rejection());
        assert_eq!(tally(&store, &caller, &rejection()), (0, 1));
    }
}

#[test]
fn v08a_20_a_restored_review_counts_if_no_review_was_erased_meanwhile() {
    for erased in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let ben = json!({ "reviewer": "user:ben" });
        let (caller, [_, remark], event) = upgraded(dir.path(), ben);
        let store = open(dir.path());
        assert_eq!(tally(&store, &caller, &rejection()), (0, 1));
        if erased {
            erase(&store, &caller, &[remark]);
            finish(&store).unwrap();
        }
        drop(store);
        restore(dir.path(), "events", event);
        assert_eq!(tally(&open(dir.path()), &caller, &rejection()), (0, 2));
    }
}

#[test]
fn v08a_07_20_a_review_that_is_erased_before_it_was_counted_has_replaced_others() {
    let dir = tempfile::tempdir().unwrap();
    let later = json!({ "decision": "approve", "decided_at": "2026-01-09T00:00:00Z" });
    let (caller, [later, remark], event) = upgraded(dir.path(), later);
    // Only in order to have an erasure whose record is damaged when votes are listed.
    let store = open(dir.path());
    let id = *erase(&store, &caller, &[remark]).erasures.first().unwrap();
    finish(&store).unwrap();
    drop(store);
    restore(dir.path(), "events", event);
    let record = damage(dir.path(), "erasures", ERASURE, id.as_bytes());
    let mut old = database(dir.path());
    old.delete_cf(old.cf_handle("meta").unwrap(), b"votes_listed").unwrap();
    old.drop_cf("beliefs").unwrap();
    drop(old);
    let store = open(dir.path());
    assert_eq!(belief(&store, &caller, &rejection()), None);
    erase(&store, &caller, &[later]);
    finish(&store).unwrap();
    drop(store);
    restore(dir.path(), "erasures", record);
    let found = belief(&open(dir.path()), &caller, &rejection()).unwrap();
    assert_eq!((found.votes.len(), found.votes[0].counts, found.unreadable), (1, false, false));
}

#[test]
fn v08a_07_20_a_crash_of_a_purge_does_not_bring_back_what_an_erased_review_had_replaced() {
    for commits in 0..100 {
        let dir = tempfile::tempdir().unwrap();
        let later = json!({ "decision": "approve", "decided_at": "2026-01-09T00:00:00Z" });
        let (caller, [later, _], event) = upgraded(dir.path(), later);
        let store = open(dir.path());
        erase(&store, &caller, &[later]);
        drop(store);
        let store = Store::open(dir.path(), failing_after(commits)).unwrap();
        let ended = finish(&store).is_ok();
        drop(store);
        restore(dir.path(), "events", event);
        let store = open(dir.path());
        for _ in 0..2 {
            let found = belief(&store, &caller, &rejection()).unwrap();
            assert_eq!((found.votes.len(), found.votes[0].counts), (1, false), "{commits}");
            finish(&store).unwrap();
        }
        if ended {
            assert!(commits > 2);
            return;
        }
    }
    unreachable!("it never ended");
}

#[test]
fn v08a_20_a_repeated_capture_says_whether_a_review_can_count() {
    [false, true].into_iter().for_each(repeat_after_upgrade);
}

fn repeat_after_upgrade(erased: bool) {
    const EVENT: u8 = 5;
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = agent(&store);
    let review = review_request(&rejection(), Some("k"));
    let send = |store: &Store| {
        let captured = store.capture(&caller, &review, || NOW).unwrap();
        (captured.replayed, captured.counted)
    };
    assert_eq!((send(&store), send(&store)), ((false, true), (true, true)));
    // It took two changes, of which the second added the belief.
    let first = store.newest_change(caller.tenant()).unwrap() - 1;
    drop(store);
    let event = damage(dir.path(), "events", EVENT, &first.to_be_bytes());
    let mut old = database(dir.path());
    old.delete_cf(old.cf_handle("meta").unwrap(), b"votes_listed").unwrap();
    old.drop_cf("beliefs").unwrap();
    drop(old);
    assert_eq!(send(&open(dir.path())), (true, false));
    // After another was erased, nobody can tell whether it had replaced this one.
    let store = open(dir.path());
    let gone = send_review(&store, &caller, &with(rejection(), json!({ "reviewer": "user:b" })));
    if erased {
        erase(&store, &caller, &[gone]);
        finish(&store).unwrap();
    }
    drop(store);
    restore(dir.path(), "events", event);
    assert_eq!(send(&open(dir.path())), (true, !erased));
}

#[test]
fn v08a_22_a_belief_behind_very_many_erased_reviews_says_that_there_are_more() {
    const ERASED: u8 = 26;
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = agent(&store);
    let kept = send_review(&store, &caller, &rejection());
    let ben = with(rejection(), json!({ "reviewer": "user:ben" }));
    let gone = send_review(&store, &caller, &ben);
    erase(&store, &caller, &[gone]);
    drop(store);
    // As if as many as one answer reads had been erased, all newer.
    let raw = database(dir.path());
    let copies: Vec<_> = (0..20_000).map(|_| Uuid::now_v7()).collect();
    for (family, kind) in [("beliefs", VOTE), ("erasures", ERASED)] {
        let family = raw.cf_handle(family).unwrap();
        let mut all = raw.iterator_cf(family, IteratorMode::Start).map(Result::unwrap);
        let (key, value) =
            all.find(|(key, _)| key[0] == kind && key.ends_with(gone.as_bytes())).unwrap();
        for copy in &copies {
            let key = [&key[..key.len() - 16], copy.as_bytes()].concat();
            raw.put_cf(family, key, &value).unwrap();
        }
    }
    drop(raw);
    let store = open(dir.path());
    let found = belief(&store, &caller, &rejection()).unwrap();
    assert_eq!((found.votes.len(), found.more), (0, true));
    // Without any other, its names are gone too.
    erase(&store, &caller, &[kept]);
    assert_eq!(belief(&store, &caller, &rejection()), None);
}

//! V08a: events of one run or conversation, and beliefs seen by those who may not.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use std::sync::atomic::{AtomicBool, Ordering};

use anvay_core::{Action, CaptureRequest, Decision, Modality};
use anvay_storage::{Episode, Identity, Store, StoreError};
use serde_json::json;
use support::erasures::{erase, eraser, purge, rewrite};
use support::facts::{at, scope};
use support::reviews::{agent, belief, rejection, send_review, tally, topic, with};
use support::{NOW, SCOPE, database, grant, open, request};
use uuid::Uuid;

fn say(
    store: &Store, by: &Identity, words: &str, observed: i64, modality: Modality, labels: &[&str],
) -> Uuid {
    let labels = labels.iter().map(|label| (*label).to_owned()).collect();
    let request = CaptureRequest {
        observed_at: at(observed),
        modality,
        labels,
        idempotency_key: None,
        ..request(words)
    };
    store.capture(by, &request, || NOW).unwrap().event_id
}

fn episode(store: &Store, by: &Identity, label: &str, most: usize) -> Option<Episode> {
    store.episode(by, &scope(SCOPE), label, most, || NOW).unwrap()
}

fn ids(episode: &Episode) -> Vec<Uuid> {
    episode.events.iter().map(|event| event.event_id).collect()
}

#[test]
fn v08a_17_an_episode_has_the_events_that_are_left_in_order_and_feedback_first() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = agent(&store);
    let observed = Modality::Observation;
    let last = say(&store, &caller, "third", 30, observed, &["run:1"]);
    let first = say(&store, &caller, "first", 10, observed, &["run:1", "conversation:9"]);
    let judged = say(&store, &caller, "zU6m wrong", 20, Modality::Feedback, &["run:1"]);
    say(&store, &caller, "other", 5, observed, &["run:12", "run", "run:", "team:1"]);
    let found = episode(&store, &caller, "run:1", 8).unwrap();
    assert_eq!(ids(&found), [judged, first, last]);
    assert_eq!((found.started_at, found.ended_at, found.count), (at(10), at(30), 3));
    assert_eq!(ids(&episode(&store, &caller, "run:1", 1).unwrap()), [judged]);
    assert_eq!(episode(&store, &caller, "conversation:9", 8).unwrap().count, 1);
    for label in ["run", "run:", "team:1", "run:2", "run:1\0"] {
        assert_eq!(episode(&store, &caller, label, 8), None, "{label:?}");
    }
    erase(&store, &caller, &[judged, last]);
    for _ in 0..2 {
        let found = episode(&store, &caller, "run:1", 8).unwrap();
        assert_eq!((ids(&found), found.count, found.ended_at), (vec![first], 1, at(10)));
        purge(&store);
    }
    erase(&store, &caller, &[first]);
    purge(&store);
    assert_eq!(episode(&store, &caller, "run:1", 8), None);
    assert!(rewrite(&store).unwrap());
    let files = std::fs::read_dir(dir.path().join("db")).unwrap();
    let left = files.map(|file| std::fs::read(file.unwrap().path()).unwrap());
    let label = b"conversation:9";
    assert_eq!(left.filter(|file| file.windows(label.len()).any(|part| part == label)).count(), 0);
}

#[test]
fn v08a_20_events_of_an_earlier_version_are_in_their_episodes() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = agent(&store);
    let events: Vec<_> = (0..3)
        .map(|n| say(&store, &caller, "told", n, Modality::Observation, &["run:1"]))
        .collect();
    erase(&store, &caller, &events[..1]);
    let before = store.newest_change(caller.tenant()).unwrap();
    drop(store);
    let mut old = database(dir.path());
    old.delete_cf(old.cf_handle("meta").unwrap(), b"votes_listed").unwrap();
    old.drop_cf("beliefs").unwrap();
    drop(old);
    let store = open(dir.path());
    for _ in 0..2 {
        assert_eq!(ids(&episode(&store, &caller, "run:1", 8).unwrap()), events[1..]);
        purge(&store);
    }
    assert_eq!(store.newest_change(caller.tenant()).unwrap(), before);
}

/// How many beliefs a caller gets that knows one ID.
fn recall_one(
    store: &Store, by: &Identity, name: &str, belief_id: Uuid, revision: u64,
) -> Result<usize, StoreError> {
    let campaign = topic(&rejection()).campaign;
    let mut found = 0;
    let count = |_| {
        found += 1;
        true
    };
    store.recall_beliefs(by, &scope(name), [(belief_id, revision)], &campaign, || NOW, count)?;
    Ok(found)
}

#[test]
fn v08a_16_nobody_else_learns_of_a_belief_or_an_episode() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = agent(&store);
    let stranger = eraser(&store, "stranger");
    let labelled = CaptureRequest {
        labels: vec!["run:1".into()],
        ..support::reviews::review_request(&rejection(), None)
    };
    store.capture(&caller, &labelled, || NOW).unwrap();
    let belief_id = topic(&rejection()).id(&scope(SCOPE));
    let hidden = |by: &Identity| {
        assert_eq!(store.belief(by, belief_id, || NOW).unwrap(), None);
        assert_eq!(store.belief(by, Uuid::nil(), || NOW).unwrap(), None);
    };
    hidden(&stranger);
    assert_eq!(episode(&store, &stranger, "run:1", 8), None);
    let revision = store.newest_change(caller.tenant()).unwrap();
    let recalled = |by: &Identity, scope: &str| recall_one(&store, by, scope, belief_id, revision);
    assert_eq!(recalled(&caller, SCOPE).unwrap(), 1);
    assert_eq!(recalled(&stranger, SCOPE).unwrap(), 0);
    // The index may be wrong about the scope of a belief.
    let other = format!("{SCOPE}/user:a");
    store.put_grant(caller.tenant(), &grant("agent:one", &other, Action::Recall)).unwrap();
    assert_eq!(recalled(&caller, &other).unwrap(), 0);
    let revoked = anvay_core::Grant { revoked: true, ..grant("agent:one", SCOPE, Action::Recall) };
    store.put_grant(caller.tenant(), &revoked).unwrap();
    hidden(&caller);
    assert!(matches!(recalled(&caller, SCOPE), Err(StoreError::Denied)));
    let denied = store.episode(&caller, &scope(SCOPE), "run:1", 8, || NOW);
    assert!(matches!(denied, Err(StoreError::Denied)));
}

#[test]
fn v08a_08_no_answer_after_an_erasure_has_a_vote_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = agent(&store);
    let stop = AtomicBool::new(false);
    std::thread::scope(|threads| {
        threads.spawn(|| {
            let ben = with(rejection(), json!({ "reviewer": "user:ben" }));
            while !stop.load(Ordering::Relaxed) {
                send_review(&store, &caller, &ben);
            }
        });
        threads.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                purge(&store);
            }
        });
        for _ in 0..100 {
            let gone = send_review(&store, &caller, &rejection());
            let found = belief(&store, &caller, &rejection()).unwrap();
            assert!(found.sources(Decision::Reject).any(|id| id == gone) || found.more);
            erase(&store, &caller, &[gone]);
            let found = belief(&store, &caller, &rejection());
            let votes = found.iter().flat_map(|belief| &belief.votes);
            assert!(votes.into_iter().all(|vote| vote.reviewer.as_str() == "user:ben"));
        }
        stop.store(true, Ordering::Relaxed);
    });
    assert_eq!(tally(&store, &caller, &rejection()), (0, 1));
}

//! V08a: turning a lesson into a policy, and what erasures leave of it.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use anvay_core::{Action, Decision};
use anvay_storage::{Identity, Promotion, Question, Store, StoreError};
use serde_json::{Value, json};
use support::erasures::{erase, left_in_files, purge, rewrite};
use support::facts::{at, scope};
use support::reviews::{POLICIES, agent, person, promotion, rejection, send_review, topic, with};
use support::{NOW, SCOPE, grant, open};
use uuid::Uuid;

fn approve(store: &Store, by: &Identity, promotion: &Promotion) -> Result<Uuid, StoreError> {
    store.promote(by, promotion, || NOW).map(|promoted| promoted.event_id)
}

fn lesson() -> Promotion {
    promotion(topic(&rejection()).id(&scope(SCOPE)))
}

/// The values of all policies.
fn policies(store: &Store, by: &Identity) -> Vec<Value> {
    let question = Question {
        subject: "list vendors".into(),
        predicate: None,
        qualifiers: [].into(),
        valid_at: Some(at(50)),
        known_at: None,
        limit: 10,
    };
    let answer = store.ask(by, &scope(POLICIES), &question, || NOW).unwrap();
    let versions = answer.claims.into_iter().flat_map(|claim| claim.versions);
    versions.map(|version| version.value).collect()
}

fn unchanged(store: &Store, tenant: Uuid, act: impl FnOnce()) {
    let before = store.newest_change(tenant).unwrap();
    act();
    assert_eq!(store.newest_change(tenant).unwrap(), before);
}

#[test]
fn v08a_11_only_a_person_with_both_permissions_promotes() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let agent = agent(&store);
    let tenant = agent.tenant();
    let lena = person(&store, &agent);
    send_review(&store, &agent, &rejection());
    let missing = promotion(Uuid::nil());
    let denied = |by: &Identity| {
        unchanged(&store, tenant, || {
            for request in [&lesson(), &missing] {
                assert!(matches!(approve(&store, by, request), Err(StoreError::Denied)));
            }
        });
    };
    denied(&agent);
    store.put_grant(tenant, &grant("agent:one", POLICIES, Action::Promote)).unwrap();
    denied(&agent);
    let revoked = |scope, action| {
        let grant = grant("user:lena", scope, action);
        store.put_grant(tenant, &anvay_core::Grant { revoked: true, ..grant.clone() }).unwrap();
        denied(&lena);
        store.put_grant(tenant, &grant).unwrap();
    };
    revoked(SCOPE, Action::Recall);
    revoked(POLICIES, Action::Promote);
    assert!(matches!(approve(&store, &lena, &missing), Err(StoreError::Denied)));
    approve(&store, &lena, &lesson()).unwrap();
    assert_eq!(policies(&store, &lena), [json!("no")]);
}

#[test]
fn v08a_12_a_belief_without_a_majority_is_not_promoted() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let agent = agent(&store);
    let lena = person(&store, &agent);
    send_review(&store, &agent, &rejection());
    let refused = |request: &Promotion| {
        unchanged(&store, agent.tenant(), || {
            assert!(matches!(approve(&store, &lena, request), Err(StoreError::NoMajority)));
        });
    };
    refused(&Promotion { decision: Decision::Approve, ..lesson() });
    for reviewer in ["user:ben", "user:cleo"] {
        let other = json!({ "reviewer": reviewer, "decision": "approve" });
        send_review(&store, &agent, &with(rejection(), other));
        refused(&lesson());
    }
    // Nor one that contradicts what is known, or into the scope that it comes from.
    approve(&store, &lena, &Promotion { decision: Decision::Approve, ..lesson() }).unwrap();
    let contrary = Promotion { decision: Decision::Approve, value: json!("yes"), ..lesson() };
    unchanged(&store, agent.tenant(), || {
        let refused = approve(&store, &lena, &contrary);
        assert!(matches!(refused, Err(StoreError::FactConflict { revision: 1 })));
        let blank = Promotion { reason: " ".into(), ..contrary.clone() };
        assert!(matches!(approve(&store, &lena, &blank), Err(StoreError::Invalid(_))));
    });
    store.put_grant(agent.tenant(), &grant("user:lena", SCOPE, Action::Promote)).unwrap();
    let here = Promotion { target: scope(SCOPE), ..contrary };
    assert!(matches!(approve(&store, &lena, &here), Err(StoreError::Invalid(_))));
}

#[test]
fn v08a_13_a_policy_tells_nothing_about_its_reviews() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let agent = agent(&store);
    let lena = person(&store, &agent);
    let review = send_review(&store, &agent, &rejection());
    let approval = approve(&store, &lena, &lesson()).unwrap();
    let event = store.event(&lena, approval, || NOW).unwrap().unwrap();
    assert_eq!(event.actor.as_str(), "user:lena");
    let told = serde_json::to_string(&event).unwrap();
    assert!(told.contains("They do not reach buyers."));
    let belief_id = lesson().belief_id;
    for hidden in
        ["asha", "directories", "payroll\"", SCOPE, &review.to_string(), &belief_id.to_string()]
    {
        assert!(!told.contains(hidden), "{hidden}: {told}");
    }
}

#[test]
fn v08a_14_v10b_22_a_policy_goes_with_the_last_review_behind_it() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let agent = agent(&store);
    let lena = person(&store, &agent);
    let reviews = [
        send_review(&store, &agent, &rejection()),
        send_review(&store, &agent, &rejection()),
        send_review(&store, &agent, &with(rejection(), json!({ "reviewer": "user:ben" }))),
    ];
    let approval = approve(&store, &lena, &lesson()).unwrap();
    // Not one of those that it was approved for.
    send_review(&store, &agent, &with(rejection(), json!({ "reviewer": "user:cleo" })));
    erase(&store, &agent, &reviews[..1]);
    purge(&store);
    erase(&store, &agent, &reviews[1..2]);
    assert_eq!(policies(&store, &lena), [json!("no")]);
    let done = erase(&store, &agent, &reviews);
    // Its own erasure belongs to a scope that the caller need not know.
    assert_eq!((done.erased, done.erasures.len()), (1, 3));
    // Three that were asked for, and that of the policy.
    assert_eq!(store.unfinished_erasures().unwrap().len(), 4);
    // The one asked for has the last number in the ledger. Once that is stored elsewhere, so
    // is the one of the policy.
    let last = store.control_head().unwrap().sequence;
    let number = |id| store.erasure(&agent, id, || NOW).unwrap().unwrap().control_sequence;
    assert_eq!(done.erasures.iter().map(|id| number(*id)).max(), Some(last));
    for _ in 0..2 {
        assert_eq!(policies(&store, &lena), Vec::<Value>::new());
        assert!(store.event(&lena, approval, || NOW).unwrap().is_none());
        purge(&store);
    }
    assert!(rewrite(&store).unwrap());
    let word = b"They do not reach buyers.";
    assert_eq!(left_in_files(dir.path(), &[word]), Vec::<String>::new());
}

#[test]
fn v08a_14_a_policy_outlives_a_change_of_mind_and_can_be_erased_alone() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let agent = agent(&store);
    let lena = person(&store, &agent);
    let review = send_review(&store, &agent, &rejection());
    let approval = approve(&store, &lena, &lesson()).unwrap();
    let later = json!({ "decision": "approve", "decided_at": "2026-01-09T00:00:00Z" });
    send_review(&store, &agent, &with(rejection(), later));
    assert_eq!(policies(&store, &lena), [json!("no")]);
    store.erase_events(&lena, &scope(POLICIES), &[approval], || NOW).unwrap();
    purge(&store);
    assert_eq!(policies(&store, &lena), Vec::<Value>::new());
    // Nothing is left of the promotion that this could stumble over.
    erase(&store, &agent, &[review]);
    purge(&store);
    assert_eq!(store.unfinished_erasures().unwrap().len(), 2);
}

#[test]
fn v08a_15_a_key_promotes_once_and_never_again_after_an_erasure() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let agent = agent(&store);
    let lena = person(&store, &agent);
    let review = send_review(&store, &agent, &rejection());
    let keyed = Promotion { idempotency_key: Some("k".into()), ..lesson() };
    let first = store.promote(&lena, &keyed, || NOW).unwrap();
    drop(store);
    let store = open(dir.path());
    let again = store.promote(&lena, &keyed, || at(5_000)).unwrap();
    assert_eq!(
        (again.event_id, again.claim_id, again.revision),
        (first.event_id, first.claim_id, Some(1))
    );
    assert!(again.replayed && !first.replayed);
    let changed = Promotion { reason: "Another.".into(), ..keyed.clone() };
    let refused = approve(&store, &lena, &changed);
    assert!(matches!(refused, Err(StoreError::PayloadMismatch { .. })));
    erase(&store, &agent, &[review]);
    for _ in 0..2 {
        assert!(matches!(approve(&store, &lena, &keyed), Err(StoreError::Erased)));
        purge(&store);
    }
}

#[test]
fn v08a_15_promotions_that_race_with_an_erasure_leave_no_policy_without_a_review() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let agent = agent(&store);
    let lena = person(&store, &agent);
    for round in 0..50 {
        let subject = format!("list {round}");
        let review = with(rejection(), json!({ "subject": subject }));
        let source = send_review(&store, &agent, &review);
        let mut request = promotion(topic(&review).id(&scope(SCOPE)));
        request.claim.qualifiers = [("round".to_owned(), round.to_string())].into();
        std::thread::scope(|threads| {
            threads.spawn(|| {
                let done = approve(&store, &lena, &request);
                assert!(matches!(done, Ok(_) | Err(StoreError::Denied)), "{done:?}");
            });
            erase(&store, &agent, &[source]);
        });
        assert_eq!(policies(&store, &lena), Vec::<Value>::new());
    }
}

#[test]
fn v08a_12_a_policy_can_follow_one_whose_erasure_is_not_purged() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let agent = agent(&store);
    let lena = person(&store, &agent);
    let review = send_review(&store, &agent, &rejection());
    approve(&store, &lena, &lesson()).unwrap();
    erase(&store, &agent, &[review]);
    send_review(&store, &agent, &rejection());
    approve(&store, &lena, &Promotion { value: json!("never"), ..lesson() }).unwrap();
    assert_eq!(policies(&store, &lena), [json!("never")]);
    purge(&store);
    assert_eq!(policies(&store, &lena), [json!("never")]);
}

#[test]
fn v08a_12_a_majority_among_only_some_of_the_reviews_is_not_enough() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let agent = agent(&store);
    let lena = person(&store, &agent);
    for reviewer in ["user:ben", "user:cleo"] {
        let other = json!({ "reviewer": reviewer, "decision": "approve" });
        send_review(&store, &agent, &with(rejection(), other));
    }
    let copies: Vec<_> = (0..1_000).map(|_| send_review(&store, &agent, &rejection())).collect();
    assert!(matches!(approve(&store, &lena, &lesson()), Err(StoreError::NoMajority)));
    erase(&store, &agent, &copies[..10]);
    assert!(matches!(approve(&store, &lena, &lesson()), Err(StoreError::NoMajority)));
    let approval = Promotion { decision: Decision::Approve, ..lesson() };
    approve(&store, &lena, &approval).unwrap();
}

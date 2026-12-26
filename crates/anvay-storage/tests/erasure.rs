//! Erasing events, and what becomes of all that rests on them.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]
// Each test tells one story from start to end.
#![allow(clippy::too_many_lines)]

mod support;

use anvay_core::{Action, CaptureRequest, Cardinality, Fingerprint, JobPolicy};
use anvay_storage::{ErasureState, FactChange, FactRequest, Finished, Outcome, Store, StoreError};
use serde_json::json;
use support::erasures::{capture, erase, eraser, from, purge};
use support::facts::{
    ALWAYS, OTHER, at, claims, correct, guess, record, scope, send, span, values,
};
use support::{NOW, SCOPE, database, grant, login, open, request, tenant_with_access};
use uuid::Uuid;

#[test]
fn v10a_02_04_a_value_with_only_an_erased_source_is_gone_at_once_and_nothing_replaces_it() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = eraser(&store, "t");
    let [first, second] = ["one", "two"].map(|key| capture(&store, &caller, key));
    send(&store, &caller, &from(first, record(json!(5), ALWAYS)), 10);
    send(&store, &caller, &from(second, correct(Some(json!(8)), span(50, 90), 1)), 20);
    let head = claims(&store, &caller, 60, None).remove(0);
    erase(&store, &caller, &[second]);
    for purged in [false, true] {
        let now = |valid| values(&store, &caller, valid, None);
        assert_eq!((now(40), now(60), now(95)), (vec![json!(5)], vec![], vec![json!(5)]));
        assert_eq!(values(&store, &caller, 60, Some(20)), [] as [serde_json::Value; 0]);
        // The first value was known until then, but no longer why it ended.
        let before = claims(&store, &caller, 60, Some(15)).remove(0).versions.remove(0);
        assert_eq!((before.value, before.recorded), (json!(5), span(10, 20)));
        let closed_by = before.closed_by.unwrap();
        assert_eq!((closed_by.sources, closed_by.reason), (vec![], None));
        let mut seen = 0;
        let candidates = [(head.claim_id, store.newest_change(caller.tenant()).unwrap())];
        let recalled = store.recall_facts(
            &caller,
            &scope(SCOPE),
            candidates,
            || at(60),
            |_| {
                seen += 1;
                true
            },
        );
        assert_eq!((seen, recalled.is_ok()), (0, true), "purged: {purged}");
        purge(&store);
    }
}

#[test]
fn v10a_02_a_search_for_an_erased_value_does_not_find_what_else_the_claim_has() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = eraser(&store, "t");
    let source = capture(&store, &caller, "one");
    send(&store, &caller, &guess(json!("left")), 5);
    send(&store, &caller, &from(source, record(json!("erased"), ALWAYS)), 10);
    let claim_id = claims(&store, &caller, 60, None).remove(0).claim_id;
    // As the index tells it: the claim, and the change by which it knows it.
    let recalled = |store: &Store, change| {
        let found = [(claim_id, change)];
        let mut seen = 0;
        let count = |_| {
            seen += 1;
            true
        };
        store.recall_facts(&caller, &scope(SCOPE), found, || at(60), count).unwrap();
        seen
    };
    let newest = || store.newest_change(caller.tenant()).unwrap();
    let indexed = newest();
    assert_eq!(recalled(&store, indexed), 1);
    erase(&store, &caller, &[source]);
    // The index may have found it by the erased value, until it has followed the purge.
    assert!(store.scope_changed_after(caller.tenant(), &scope(SCOPE), indexed).unwrap());
    assert_eq!(recalled(&store, indexed), 0);
    let left = claims(&store, &caller, 60, None).remove(0).versions;
    assert_eq!((left.len(), &left[0].value), (1, &json!("left")));
    purge(&store);
    assert_eq!(recalled(&store, indexed), 0);
    assert_eq!(recalled(&store, newest()), 1);
}

#[test]
fn v10a_02_nor_does_a_search_for_an_erased_unverified_value() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = eraser(&store, "t");
    let source = capture(&store, &caller, "one");
    send(&store, &caller, &record(json!("left"), ALWAYS), 5);
    send(&store, &caller, &from(source, guess(json!("erased"))), 10);
    let claim_id = claims(&store, &caller, 60, None).remove(0).claim_id;
    let indexed = store.newest_change(caller.tenant()).unwrap();
    erase(&store, &caller, &[source]);
    for _ in 0..2 {
        let (mut seen, found) = (0, [(claim_id, indexed)]);
        let count = |_| {
            seen += 1;
            true
        };
        store.recall_facts(&caller, &scope(SCOPE), found, || at(60), count).unwrap();
        assert_eq!(seen, 0);
        purge(&store);
    }
    assert_eq!(claims(&store, &caller, 60, None)[0].revision, 1);
}

#[test]
fn v10a_06_an_erased_value_does_not_decide_how_many_there_can_be() {
    for (purged, guessed) in [(false, false), (false, true), (true, false), (true, true)] {
        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path());
        let caller = eraser(&store, "t");
        let source = capture(&store, &caller, "one");
        send(&store, &caller, &from(source, record(json!(5), span(0, 50))), 10);
        if guessed {
            send(&store, &caller, &guess(json!(1)), 11);
        }
        erase(&store, &caller, &[source]);
        if purged {
            purge(&store);
        }
        let mut many = record(json!(7), ALWAYS);
        if let FactChange::Record { cardinality, .. } = &mut many.change {
            *cardinality = Cardinality::Many;
        }
        send(&store, &caller, &many, 20);
        assert_eq!(claims(&store, &caller, 60, None)[0].cardinality, Some(Cardinality::Many));
        purge(&store);
        // What is left of a value still decides it.
        let other = store.change_fact(&caller, &record(json!(8), ALWAYS), || at(30));
        assert!(matches!(other, Err(StoreError::Invalid(_))), "{other:?}");
    }
}

#[test]
fn v10a_03_05_what_has_another_source_stays_and_guesses_change_no_revision() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = eraser(&store, "t");
    let [first, second, third] = ["one", "two", "three"].map(|key| capture(&store, &caller, key));
    let both = FactRequest { sources: vec![first, second], ..record(json!(5), ALWAYS) };
    send(&store, &caller, &both, 10);
    send(&store, &caller, &from(third, guess(json!(7))), 20);
    erase(&store, &caller, &[first, third]);
    for _ in 0..2 {
        let claim = claims(&store, &caller, 60, None).remove(0);
        assert_eq!((claim.revision, claim.versions.len()), (1, 1));
        assert_eq!(claim.versions[0].basis.sources, [second]);
        purge(&store);
    }
    erase(&store, &caller, &[second]);
    assert_eq!(claims(&store, &caller, 60, None), [] as [anvay_storage::ClaimState; 0]);
    purge(&store);
    assert_eq!(claims(&store, &caller, 60, None), [] as [anvay_storage::ClaimState; 0]);
    assert_eq!(store.claim_ids_after(caller.tenant(), None, 9).unwrap(), [] as [uuid::Uuid; 0]);
    // A correction from before cannot match what is recorded later.
    assert_eq!(send(&store, &caller, &record(json!(9), ALWAYS), 30), 3);
}

#[test]
fn v10a_06_what_is_hidden_conflicts_with_nothing_and_cannot_be_corrected() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = eraser(&store, "t");
    let source = capture(&store, &caller, "one");
    send(&store, &caller, &from(source, record(json!(5), ALWAYS)), 10);
    erase(&store, &caller, &[source]);
    let stale = correct(Some(json!(6)), ALWAYS, 1);
    let refused = store.change_fact(&caller, &stale, || at(20));
    assert!(matches!(refused, Err(StoreError::FactChanged { revision: 2 })), "{refused:?}");
    assert_eq!(send(&store, &caller, &record(json!(7), ALWAYS), 30), 3);
    let cites = store.change_fact(&caller, &from(source, guess(json!(1))), || at(40));
    assert!(matches!(cites, Err(StoreError::Invalid(_))));
    purge(&store);
    assert_eq!(values(&store, &caller, 60, None), [json!(7)]);
}

#[test]
fn v10a_07_a_late_retry_brings_nothing_back() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = eraser(&store, "t");
    let source = capture(&store, &caller, "one");
    let kept = capture(&store, &caller, "two");
    let keyed = |fact| FactRequest { idempotency_key: Some("f".into()), ..fact };
    let fact = keyed(from(source, record(json!(5), ALWAYS)));
    send(&store, &caller, &fact, 10);
    let partly = FactRequest {
        sources: vec![source, kept],
        idempotency_key: Some("g".into()),
        ..guess(json!(1))
    };
    send(&store, &caller, &partly, 11);
    erase(&store, &caller, &[source]);
    for _ in 0..2 {
        for text in ["one", "changed"] {
            let retry = CaptureRequest { idempotency_key: Some("one".into()), ..request(text) };
            assert!(matches!(store.capture(&caller, &retry, || NOW), Err(StoreError::Erased)));
        }
        let retry = store.change_fact(&caller, &fact, || at(20));
        assert!(matches!(retry, Err(StoreError::Erased)));
        assert!(store.change_fact(&caller, &partly, || at(20)).unwrap().replayed);
        purge(&store);
    }
    assert_eq!(store.record_counts(caller.tenant()).unwrap().events, 1);
    drop(store);
    // The content could be guessed from its hash.
    let database = database(dir.path());
    let without_hash = |family| {
        let family = database.cf_handle(family).unwrap();
        let entries = database.iterator_cf(family, rocksdb::IteratorMode::Start);
        let values = entries.map(|entry| String::from_utf8_lossy(&entry.unwrap().1).into_owned());
        values.filter(|value| value.contains(r#""fingerprint":null"#)).count()
    };
    assert_eq!((without_hash("events"), without_hash("knowledge")), (1, 1));
}

#[test]
fn v10a_08_no_job_of_an_erased_event_is_left_or_can_finish() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = eraser(&store, "t");
    let worker = Uuid::now_v7();
    let policy = JobPolicy { max_attempts: 1, ..JobPolicy::default() };
    let failed = capture(&store, &caller, "failed");
    let lease = store.exchange(worker, &[], 1, &policy, || NOW).unwrap().claimed[0];
    let outcome = Outcome::Failed(anvay_core::JobError::Unavailable);
    store.exchange(worker, &[Finished { lease, outcome }], 0, &policy, || NOW).unwrap();
    let running = capture(&store, &caller, "running");
    let lease = store.exchange(worker, &[], 1, &policy, || NOW).unwrap().claimed[0];
    assert_eq!(lease.event_id, running);
    let waiting = capture(&store, &caller, "waiting");
    let result = Fingerprint::of(&1).unwrap();
    let finish = |store: &Store| {
        let finished = Finished { lease, outcome: Outcome::Done(result) };
        store.exchange(worker, &[finished], 9, &policy, || NOW).unwrap()
    };
    erase(&store, &caller, &[failed, running, waiting]);
    let listed = || store.failed_jobs(&caller, &scope(SCOPE), None, 9, || NOW).unwrap().jobs;
    assert_eq!(listed(), []);
    assert_eq!(store.leased_event(&lease).unwrap(), None);
    // Before the purge the worker may still come back, and finds nothing to do.
    let late = finish(&store);
    assert_eq!((late.finished, late.claimed.len()), (vec![None], 0));
    purge(&store);
    let later = finish(&store);
    assert_eq!((later.finished, later.claimed.len(), later.abandoned), (vec![None], 0, 0));
    let counts = store.record_counts(caller.tenant()).unwrap();
    assert_eq!((counts.events, counts.jobs, counts.receipts), (0, 0, 3));
    assert_eq!(
        store.failed_jobs(&caller, &scope(SCOPE), None, 9, || NOW).unwrap().jobs,
        [] as [(uuid::Uuid, anvay_storage::Job); 0]
    );
    drop(store);
    let store = open(dir.path());
    let stats = store.queue_stats(NOW).unwrap();
    assert_eq!((stats.ready, stats.leased, stats.failed), (0, 0, 0));
}

#[test]
fn v10a_14_15_16_17_only_known_events_of_the_scope_are_erased_and_the_ledger_has_no_content() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = eraser(&store, "t");
    let id = capture(&store, &caller, "secret");
    for action in [Action::Capture, Action::Lookup] {
        store.put_grant(caller.tenant(), &grant("agent:one", OTHER, action)).unwrap();
    }
    let elsewhere = CaptureRequest { scope: scope(OTHER), ..request("other") };
    let elsewhere = store.capture(&caller, &elsewhere, || NOW).unwrap().event_id;
    let stranger = tenant_with_access(&store, "s");
    let theirs = store.capture(&login(&store, "s"), &request("x"), || NOW).unwrap().event_id;
    store.put_grant(stranger, &grant("agent:one", SCOPE, Action::Erase)).unwrap();
    let unknown = Uuid::now_v7();

    let before = store.control_sequence().unwrap();
    let denied = store.erase_events(&caller, &scope(OTHER), &[elsewhere, unknown], || NOW);
    assert!(matches!(denied, Err(StoreError::Denied)));
    for ids in [vec![], (0..10_001).map(|_| Uuid::now_v7()).collect()] {
        let refused = store.erase_events(&caller, &scope(SCOPE), &ids, || NOW);
        assert!(matches!(refused, Err(StoreError::Invalid(_))));
    }
    assert_eq!(erase(&store, &login(&store, "s"), &[id]).not_found, [id]);
    assert_eq!(store.control_sequence().unwrap(), before);

    let done = erase(&store, &caller, &[id, theirs, id, elsewhere, unknown]);
    let mut not_found = vec![theirs, elsewhere, unknown];
    not_found.sort_unstable();
    assert_eq!((done.erased, &done.not_found), (1, &not_found));
    let again = erase(&store, &caller, &[id]);
    assert_eq!((again.erased, &again.erasures), (0, &done.erasures));
    assert!(store.event(&caller, elsewhere, || NOW).unwrap().is_some());

    let erasure_id = *done.erasures.first().unwrap();
    let erasure = store.erasure(&caller, erasure_id, || NOW).unwrap().unwrap();
    assert_eq!((erasure.events(), erasure.control_sequence), (1, before + 1));
    assert_eq!((erasure.requested_at, erasure.actor.as_str()), (NOW, "agent:one"));
    assert_eq!(store.control_sequence().unwrap(), before + 1);
    assert_eq!(store.erasure(&login(&store, "s"), erasure_id, || NOW).unwrap(), None);
    purge(&store);
    store.complete_erasures(&store.unfinished_erasures().unwrap(), || at(5)).unwrap();
    let erasure = store.erasure(&caller, erasure_id, || NOW).unwrap().unwrap();
    assert_eq!(erasure.state, ErasureState::Complete { at: at(5) });
    drop(store);
    let database = database(dir.path());
    let ledger = database.cf_handle("erasures").unwrap();
    let mut entries = 0;
    for entry in database.iterator_cf(ledger, rocksdb::IteratorMode::Start) {
        let (key, value) = entry.unwrap();
        assert!(
            !<[_; 2]>::from((key, value))
                .iter()
                .any(|part| part.windows(6).any(|part| part == b"secret"))
        );
        entries += 1;
    }
    assert_eq!(entries, 2);
}

#[test]
fn v10a_19_a_damaged_fact_holds_up_only_its_own_erasure() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = eraser(&store, "t");
    let [first, second] = ["one", "two"].map(|key| capture(&store, &caller, key));
    let mut fact = from(first, record(json!(5), ALWAYS));
    send(&store, &caller, &fact, 10);
    fact.claim.subject = "other".into();
    fact.sources = vec![second];
    send(&store, &caller, &fact, 10);
    drop(store);
    let database = database(dir.path());
    let knowledge = database.cf_handle("knowledge").unwrap();
    let known = database.iterator_cf(knowledge, rocksdb::IteratorMode::Start);
    let first_text = first.to_string();
    let damaged = known
        .map(Result::unwrap)
        .find(|(key, value)| key[0] == 19 && String::from_utf8_lossy(value).contains(&first_text));
    let (key, value) = damaged.unwrap();
    database.put_cf(knowledge, &key, b"\x01{").unwrap();
    drop(database);
    let store = open(dir.path());
    let broken = *erase(&store, &caller, &[first]).erasures.first().unwrap();
    erase(&store, &caller, &[second]);
    for unfinished in store.unfinished_erasures().unwrap() {
        let step = store.purge_step(unfinished.tenant, unfinished.id);
        assert_eq!(step.is_err(), unfinished.id == broken);
    }
    let state = |store: &Store| store.erasure(&caller, broken, || NOW).unwrap().unwrap().state;
    assert!(matches!(state(&store), ErasureState::Hidden { .. }));
    assert_eq!(store.event(&caller, first, || NOW).unwrap(), None);
    drop(store);
    let database = self::database(dir.path());
    database.put_cf(database.cf_handle("knowledge").unwrap(), &key, value).unwrap();
    drop(database);
    let store = open(dir.path());
    assert_eq!(values(&store, &caller, 60, None), [] as [serde_json::Value; 0]);
    purge(&store);
    assert!(matches!(state(&store), ErasureState::Purged { .. }));
    assert_eq!(store.claim_ids_after(caller.tenant(), None, 9).unwrap(), [] as [uuid::Uuid; 0]);
}

#[test]
fn a_damaged_tenant_record_does_not_keep_the_store_from_opening() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = eraser(&store, "t");
    capture(&store, &caller, "one");
    let damaged = store.create_tenant().unwrap();
    drop(store);
    let database = database(dir.path());
    let key = [&[2], damaged.as_bytes().as_slice()].concat();
    database.put_cf(database.cf_handle("access").unwrap(), key, b"?").unwrap();
    drop(database);
    let store = open(dir.path());
    assert_eq!(store.tenants().unwrap().len(), 2);
    assert_eq!(store.record_counts(caller.tenant()).unwrap().events, 1);
}

#[test]
fn v10a_06_nor_does_an_erased_value_that_was_withdrawn() {
    for withdrawal_only in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path());
        let caller = eraser(&store, "t");
        let [first, second] = ["one", "two"].map(|key| capture(&store, &caller, key));
        send(&store, &caller, &from(first, record(json!(5), ALWAYS)), 10);
        send(&store, &caller, &from(second, correct(None, ALWAYS, 1)), 20);
        send(&store, &caller, &guess(json!(1)), 30);
        erase(&store, &caller, &[if withdrawal_only { second } else { first }]);
        purge(&store);
        let expected = withdrawal_only.then_some(Cardinality::One);
        assert_eq!(claims(&store, &caller, 60, None)[0].cardinality, expected);
    }
}

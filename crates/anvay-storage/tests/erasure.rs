//! Erasing events, and what becomes of all that rests on them.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use anvay_core::{Action, CaptureRequest, Fingerprint, JobPolicy, Span};
use anvay_storage::{
    Embedded, Erased, ErasureState, FactRequest, Finished, Identity, Options, Outcome, Store,
    StoreError, UnitVector, VectorSpace, VectorUpdate,
};
use serde_json::json;
use support::facts::{
    ALWAYS, OTHER, at, claims, correct, decider, guess, record, scope, send, span, values,
};
use support::{NOW, SCOPE, database, grant, login, open, request, tenant_with_access};
use uuid::Uuid;

fn eraser(store: &Store, token: &str) -> Identity {
    let caller = decider(store, token);
    for action in [Action::Erase, Action::Operate] {
        store.put_grant(caller.tenant(), &grant("agent:one", SCOPE, action)).unwrap();
    }
    caller
}

fn capture(store: &Store, caller: &Identity, key: &str) -> Uuid {
    let request = CaptureRequest { idempotency_key: Some(key.into()), ..request(key) };
    store.capture(caller, &request, || NOW).unwrap().event_id
}

fn erase(store: &Store, caller: &Identity, ids: &[Uuid]) -> Erased {
    store.erase_events(caller, &scope(SCOPE), ids, || NOW).unwrap()
}

struct StopOnDrop<'a>(&'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Everything except rewriting files.
fn purge(store: &Store) {
    for unfinished in store.unfinished_erasures().unwrap() {
        while store.purge_step(unfinished.tenant, unfinished.id).unwrap() {}
    }
}

fn from(source: Uuid, fact: FactRequest) -> FactRequest {
    FactRequest { sources: vec![source], reason: Some("because of it".into()), ..fact }
}

/// What the data directory's files hold, as they are.
fn files_with(dir: &Path, wanted: &[u8]) -> Vec<String> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files_with(&path, wanted));
        } else if let Ok(bytes) = std::fs::read(&path)
            && bytes.windows(wanted.len()).any(|part| part == wanted)
        {
            found.push(path.display().to_string());
        }
    }
    found
}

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
        assert!(values(&store, &caller, 60, Some(20)).is_empty());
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
    assert!(claims(&store, &caller, 60, None).is_empty());
    purge(&store);
    assert!(claims(&store, &caller, 60, None).is_empty());
    assert!(store.claim_ids_after(caller.tenant(), None, 9).unwrap().is_empty());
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
    assert_eq!(store.leased_event(&lease).unwrap(), None);
    // Before the purge the worker may still come back, and finds nothing to do.
    let late = finish(&store);
    assert_eq!((late.finished, late.claimed.len()), (vec![None], 0));
    purge(&store);
    let later = finish(&store);
    assert_eq!((later.finished, later.claimed.len(), later.abandoned), (vec![None], 0, 0));
    let counts = store.record_counts(caller.tenant()).unwrap();
    assert_eq!((counts.events, counts.jobs, counts.receipts), (0, 0, 3));
    assert!(store.failed_jobs(&caller, &scope(SCOPE), None, 9, || NOW).unwrap().jobs.is_empty());
    drop(store);
    let store = open(dir.path());
    let stats = store.queue_stats(NOW).unwrap();
    assert_eq!((stats.ready, stats.leased, stats.failed), (0, 0, 0));
}

/// The third commit or later that fails in this test, by the number given.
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

#[test]
fn v10a_11_an_acknowledged_erasure_survives_a_crash_at_every_write() {
    let mut ended = false;
    for commits in 0..200 {
        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path());
        let caller = eraser(&store, "t");
        let sources: Vec<_> =
            (0..70).map(|n| capture(&store, &caller, &format!("secret-{n}"))).collect();
        send(&store, &caller, &from(sources[0], record(json!("secret"), ALWAYS)), 10);
        send(&store, &caller, &from(sources[69], correct(Some(json!("x")), span(5, 9), 1)), 20);
        drop(store);

        let store = Store::open(dir.path(), failing_after(commits)).unwrap();
        let acknowledged = store.erase_events(&caller, &scope(SCOPE), &sources, || NOW).is_ok();
        let work = || -> Result<(), StoreError> {
            for unfinished in store.unfinished_erasures()? {
                while store.purge_step(unfinished.tenant, unfinished.id)? {}
            }
            let purged = store.unfinished_erasures()?;
            assert!(store.rewrite_files(&purged)?);
            store.complete_erasures(&purged, || NOW)
        };
        ended = acknowledged && work().is_ok();
        drop(store);

        let store = open(dir.path());
        let hidden = |store: &Store| {
            let gone = |id: &&Uuid| store.event(&caller, **id, || NOW).unwrap().is_none();
            let facts = [None, Some(15)].map(|known| values(store, &caller, 7, known).len());
            (sources.iter().filter(gone).count(), facts)
        };
        let expected = if acknowledged { (70, [0, 0]) } else { hidden(&store) };
        assert!([(70, [0, 0]), (0, [1, 1])].contains(&expected), "{commits}: {expected:?}");
        assert_eq!(hidden(&store), expected, "{commits}");
        purge(&store);
        let purged = store.unfinished_erasures().unwrap();
        if !purged.is_empty() {
            assert!(store.rewrite_files(&purged).unwrap());
            store.complete_erasures(&purged, || NOW).unwrap();
        }
        assert_eq!(hidden(&store), expected, "{commits}");
        let counts = store.record_counts(caller.tenant()).unwrap();
        assert_eq!(counts.events, 70 - expected.0, "{commits}");
        if ended {
            break;
        }
    }
    assert!(ended);
}

#[test]
fn erased_bytes_leave_every_file_of_the_database() {
    let dir = tempfile::tempdir().unwrap();
    let options = || Options { vectors: true, ..Options::default() };
    let store = Store::open(dir.path(), options()).unwrap();
    let caller = eraser(&store, "t");
    let tenant = caller.tenant();
    let space = VectorSpace { model: "old".into(), version: "1".into(), dimension: 2 };
    let set = store.vector_set(&space).unwrap();
    let ids = ["q8Zr2event", "kept-7Hw"].map(|key| capture(&store, &caller, key));
    let numbers = [(0.6_f32, 0.8_f32), (0.28, 0.96)];
    let updates = ids.iter().zip(numbers).map(|(event_id, (x, y))| {
        let sequence = store.event_revision(tenant, *event_id).unwrap().unwrap();
        let vector = Embedded::Vector(UnitVector::new(vec![x, y]).unwrap());
        VectorUpdate { event_id: *event_id, embedded: Some((sequence, vector)) }
    });
    store.store_vectors(&set, tenant, 2, &updates.collect::<Vec<_>>()).unwrap();
    let mut fact = from(ids[0], record(json!("v5Kd9value"), ALWAYS));
    fact.claim.subject = "n3Xs6name".into();
    send(&store, &caller, &fact, 10);
    fact.change = correct(Some(json!("m2Pb4later")), span(5, 9), 1).change;
    send(&store, &caller, &fact, 20);
    let secrets = ["q8Zr2event", "v5Kd9value", "n3Xs6name", "m2Pb4later", "because of it"];
    let vector = [0.6_f32.to_le_bytes(), 0.8_f32.to_le_bytes()].concat();
    let left = || {
        let texts = secrets.iter().map(|secret| files_with(dir.path(), secret.as_bytes()));
        texts.chain([files_with(dir.path(), &vector)]).flatten().collect::<Vec<_>>()
    };
    assert!(!left().is_empty());
    erase(&store, &caller, &ids[..1]);
    purge(&store);
    let purged = store.unfinished_erasures().unwrap();
    assert!(!left().is_empty(), "or this test would show nothing");
    assert!(store.rewrite_files(&purged).unwrap());
    // The key stays, so that a retry is recognized.
    let other = |file: &String| {
        let bytes = std::fs::read(file).unwrap();
        let key = b"q8Zr2event";
        let texts = secrets[1..].iter().any(|s| bytes.windows(s.len()).any(|p| p == s.as_bytes()));
        texts
            || bytes.windows(8).any(|part| part == vector)
            || !file.ends_with("sst")
            || !bytes.windows(key.len()).any(|part| part == key)
    };
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    // RocksDB removes old files a moment later.
    while left().iter().any(other) && std::time::Instant::now() < end {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(left().into_iter().filter(other).collect::<Vec<_>>(), Vec::<String>::new());
    assert!(!files_with(dir.path(), b"kept-7Hw").is_empty());
    assert_eq!(store.vector_entries(&set, tenant).unwrap().len(), 1);
    // The log was replaced, and writes go on.
    capture(&store, &caller, "after");
    drop(store);
    let store = Store::open(dir.path(), options()).unwrap();
    assert_eq!(store.record_counts(tenant).unwrap().events, 2);
}

#[test]
fn v10a_13_writes_go_on_while_files_are_rewritten() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = eraser(&store, "t");
    let first = capture(&store, &caller, "first");
    let written = AtomicUsize::new(0);
    let done = AtomicBool::new(false);
    std::thread::scope(|threads| {
        // Also ends the other thread if a check fails.
        let _done = StopOnDrop(&done);
        threads.spawn(|| {
            for n in 0.. {
                capture(&store, &caller, &format!("w{n}"));
                let mut fact = guess(json!(n));
                fact.claim.subject = format!("s{}", n % 7);
                send(&store, &caller, &fact, n);
                written.store(usize::try_from(n).unwrap() + 1, Ordering::Relaxed);
                if done.load(Ordering::Relaxed) {
                    break;
                }
            }
        });
        let mut next = first;
        for round in 0..15 {
            let fact = FactRequest { sources: vec![next], ..guess(json!("gone")) };
            send(&store, &caller, &fact, 1);
            erase(&store, &caller, &[next]);
            purge(&store);
            let purged = store.unfinished_erasures().unwrap();
            assert!(store.rewrite_files(&purged).unwrap());
            store.complete_erasures(&purged, || NOW).unwrap();
            next = capture(&store, &caller, &format!("next {round}"));
        }
    });
    let written = written.into_inner();
    assert!(written > 30, "{written}");
    drop(store);
    let store = open(dir.path());
    assert_eq!(store.record_counts(caller.tenant()).unwrap().events, written + 1);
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
        assert!(![key, value].iter().any(|part| part.windows(6).any(|part| part == b"secret")));
        entries += 1;
    }
    assert_eq!(entries, 2);
}

#[test]
fn v10a_18_facts_of_an_earlier_version_are_found_by_their_sources() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = eraser(&store, "t");
    let [first, second] = ["one", "two"].map(|key| capture(&store, &caller, key));
    send(&store, &caller, &from(first, record(json!(5), ALWAYS)), 10);
    let end = Span { from: at(0), to: None };
    send(&store, &caller, &from(second, correct(Some(json!(8)), end, 1)), 20);
    drop(store);
    // As phase 5 left it: without the lists and the ledger.
    let mut database = database(dir.path());
    let knowledge = database.cf_handle("knowledge").unwrap();
    for kind in [29_u8, 30] {
        database.delete_range_cf(knowledge, [kind], [kind + 1]).unwrap();
    }
    database.delete_cf(database.cf_handle("meta").unwrap(), b"dependents_listed").unwrap();
    database.drop_cf("erasures").unwrap();
    drop(database);
    let store = open(dir.path());
    erase(&store, &caller, &[first]);
    purge(&store);
    assert_eq!(values(&store, &caller, 60, None), [json!(8)]);
    assert!(values(&store, &caller, 60, Some(15)).is_empty());
    erase(&store, &caller, &[second]);
    purge(&store);
    assert!(store.claim_ids_after(caller.tenant(), None, 9).unwrap().is_empty());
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
    assert!(values(&store, &caller, 60, None).is_empty());
    purge(&store);
    assert!(matches!(state(&store), ErasureState::Purged { .. }));
    assert!(store.claim_ids_after(caller.tenant(), None, 9).unwrap().is_empty());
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

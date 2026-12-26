//! Erasing from a store that an earlier version made.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use std::path::Path;

use anvay_core::Span;
use anvay_storage::{ErasureState, FactRequest, StoreError};
use rocksdb::IteratorMode;
use serde_json::{Value, json};
use support::erasures::{capture, erase, eraser, from, purge};
use support::facts::{ALWAYS, at, correct, record, send, values};
use support::{NOW, database, open};

const CLOSED_BY_START: u8 = 23;
const RECEIPT: u8 = 21;

/// Takes away all that phase 5 did not write yet, and can damage one version.
fn make_old(dir: &Path, damaged: Option<u8>) {
    let mut database = database(dir);
    let knowledge = database.cf_handle("knowledge").unwrap();
    for kind in [29_u8, 30] {
        database.delete_range_cf(knowledge, [kind], [kind + 1]).unwrap();
    }
    for entry in database.iterator_cf(knowledge, IteratorMode::Start).map(Result::unwrap) {
        let (key, value) = entry;
        if damaged == Some(key[0]) {
            database.put_cf(knowledge, &key, b"\x01{").unwrap();
        }
        if key[0] == RECEIPT {
            let mut receipt: Value = serde_json::from_slice(&value[1..]).unwrap();
            receipt.as_object_mut().unwrap().remove("sources").unwrap();
            let old = [&value[..1], receipt.to_string().as_bytes()].concat();
            database.put_cf(knowledge, key, old).unwrap();
        }
    }
    database.delete_cf(database.cf_handle("meta").unwrap(), b"dependents_listed").unwrap();
    database.drop_cf("erasures").unwrap();
}

#[test]
fn v10a_18_facts_of_an_earlier_version_and_their_keys_are_found_by_their_sources() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = eraser(&store, "t");
    let [first, second] = ["one", "two"].map(|key| capture(&store, &caller, key));
    let keyed = |key: &str, fact| FactRequest { idempotency_key: Some(key.into()), ..fact };
    let recorded = keyed("a", from(first, record(json!(5), ALWAYS)));
    let end = Span { from: at(0), to: None };
    let corrected = keyed("b", from(second, correct(Some(json!(8)), end, 1)));
    let withdrawn = keyed("c", from(second, correct(None, end, 2)));
    for (fact, now) in [(&recorded, 10), (&corrected, 20), (&withdrawn, 30)] {
        send(&store, &caller, fact, now);
    }
    drop(store);
    make_old(dir.path(), None);
    let store = open(dir.path());
    erase(&store, &caller, &[first]);
    purge(&store);
    let retry = |fact| store.change_fact(&caller, fact, || at(40));
    assert!(matches!(retry(&recorded), Err(StoreError::Erased)));
    assert!(retry(&corrected).unwrap().replayed);
    assert_eq!(values(&store, &caller, 60, Some(25)), [json!(8)]);
    assert_eq!(values(&store, &caller, 60, Some(15)), Vec::<Value>::new());
    erase(&store, &caller, &[second]);
    purge(&store);
    for fact in [&recorded, &corrected, &withdrawn] {
        assert!(matches!(retry(fact), Err(StoreError::Erased)));
    }
    assert_eq!(store.claim_ids_after(caller.tenant(), None, 9).unwrap(), Vec::<uuid::Uuid>::new());
    drop(store);
    let database = database(dir.path());
    let knowledge = database.cf_handle("knowledge").unwrap();
    let receipts = database.iterator_cf(knowledge, IteratorMode::Start).map(Result::unwrap);
    let hashes = receipts.filter(|(key, value)| {
        key[0] == RECEIPT && !String::from_utf8_lossy(value).contains(r#""fingerprint":null"#)
    });
    assert_eq!(hashes.count(), 0);
}

#[test]
fn v10a_18_19_one_damaged_copy_of_an_old_version_does_not_hide_its_source() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = eraser(&store, "t");
    let source = capture(&store, &caller, "one");
    send(&store, &caller, &from(source, record(json!(5), ALWAYS)), 10);
    send(&store, &caller, &correct(Some(json!(8)), Span { from: at(0), to: None }, 1), 20);
    drop(store);
    make_old(dir.path(), Some(CLOSED_BY_START));
    let store = open(dir.path());
    let id = *erase(&store, &caller, &[source]).erasures.first().unwrap();
    // It is noticed, instead of being reported as complete with the other copy left.
    assert!(store.purge_step(caller.tenant(), id).is_err());
    let state = store.erasure(&caller, id, || NOW).unwrap().unwrap().state;
    assert!(matches!(state, ErasureState::Hidden { .. }));
}

#[test]
fn v10a_18_what_an_old_correction_left_of_a_value_does_not_lend_it_its_sources() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = eraser(&store, "t");
    let [first, second] = ["one", "two"].map(|key| capture(&store, &caller, key));
    let keyed = |key: &str, fact| FactRequest { idempotency_key: Some(key.into()), ..fact };
    let part = |from, to| Span { from: at(from), to: Some(at(to)) };
    send(&store, &caller, &from(first, record(json!(5), ALWAYS)), 20);
    let named = keyed("a", from(second, correct(Some(json!(8)), part(50, 60), 1)));
    let unnamed = keyed("b", correct(Some(json!(9)), part(70, 80), 2));
    send(&store, &caller, &named, 30);
    send(&store, &caller, &unnamed, 40);
    // Closes only what the second one left, which is then read last.
    send(&store, &caller, &correct(Some(json!(7)), part(62, 64), 3), 50);
    drop(store);
    make_old(dir.path(), None);
    let store = open(dir.path());
    let retry = |fact| store.change_fact(&caller, fact, || at(90));
    erase(&store, &caller, &[first]);
    purge(&store);
    assert!(retry(&named).unwrap().replayed);
    assert!(retry(&unnamed).unwrap().replayed);
    erase(&store, &caller, &[second]);
    purge(&store);
    assert!(matches!(retry(&named), Err(StoreError::Erased)));
    assert!(retry(&unnamed).unwrap().replayed);
}

#[test]
fn v10a_18_19_a_damaged_claim_does_not_hide_the_sources_of_its_old_keys() {
    const CLAIM: u8 = 17;
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = eraser(&store, "t");
    let source = capture(&store, &caller, "one");
    let recorded = from(source, record(json!(5), ALWAYS));
    let recorded = FactRequest { idempotency_key: Some("a".into()), ..recorded };
    send(&store, &caller, &recorded, 10);
    send(&store, &caller, &correct(Some(json!(8)), Span { from: at(0), to: None }, 1), 20);
    drop(store);
    make_old(dir.path(), Some(CLAIM));
    let store = open(dir.path());
    erase(&store, &caller, &[source]);
    let retry = store.change_fact(&caller, &recorded, || at(40));
    assert!(matches!(retry, Err(StoreError::Erased)), "{retry:?}");
}

#[test]
fn v10a_18_19_no_erasure_completes_beside_an_old_fact_whose_sources_are_unknown() {
    const KNOWN: u8 = 19;
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = eraser(&store, "t");
    let source = capture(&store, &caller, "one");
    send(&store, &caller, &from(source, record(json!(5), ALWAYS)), 10);
    drop(store);
    make_old(dir.path(), Some(KNOWN));
    // It is remembered, not only noticed at the first start.
    drop(open(dir.path()));
    let store = open(dir.path());
    let id = *erase(&store, &caller, &[source]).erasures.first().unwrap();
    assert!(store.purge_step(caller.tenant(), id).is_err());
    let state = store.erasure(&caller, id, || NOW).unwrap().unwrap().state;
    assert!(matches!(state, ErasureState::Hidden { .. }));
}

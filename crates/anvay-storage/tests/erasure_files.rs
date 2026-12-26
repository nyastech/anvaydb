//! Crashes during an erasure, and what the files hold after it.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]
// Each test tells one story from start to end.
#![allow(clippy::too_many_lines)]

mod support;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use anvay_core::CaptureRequest;
use anvay_storage::{
    Embedded, FactRequest, Options, Store, StoreError, UnitVector, VectorSpace, VectorUpdate,
};
use serde_json::json;
use support::erasures::{capture, erase, eraser, from, purge, rewrite};
use support::facts::{ALWAYS, correct, guess, record, scope, send, span, values};
use support::{NOW, SCOPE, open, request};
use uuid::Uuid;

struct StopOnDrop<'a>(&'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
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

/// Every commit after this many fails.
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
        send(&store, &caller, &from(sources[0], record(json!("v5Kd9Wq3"), ALWAYS)), 10);
        send(&store, &caller, &from(sources[69], correct(Some(json!("x")), span(5, 9), 1)), 20);
        drop(store);

        let store = Store::open(dir.path(), failing_after(commits)).unwrap();
        let acknowledged = store.erase_events(&caller, &scope(SCOPE), &sources, || NOW).is_ok();
        let work = || -> Result<(), StoreError> {
            for unfinished in store.unfinished_erasures()? {
                while store.purge_step(unfinished.tenant, unfinished.id)? {}
            }
            let purged = store.unfinished_erasures()?;
            assert!(rewrite(&store)?);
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
            assert!(rewrite(&store).unwrap());
            store.complete_erasures(&purged, || NOW).unwrap();
        }
        assert_eq!(hidden(&store), expected, "{commits}");
        let counts = store.record_counts(caller.tenant()).unwrap();
        assert_eq!(counts.events, 70 - expected.0, "{commits}");
        if expected.0 == 70 {
            let left = files_with(dir.path(), b"v5Kd9Wq3");
            assert_eq!(left, Vec::<String>::new(), "{commits}");
        }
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
    let ids = ["q8Zr2Hf4", "kept-7Hw"].map(|text| {
        // The key of an erased event stays, so that a retry is recognized.
        let request = CaptureRequest { idempotency_key: Some(text[..2].into()), ..request(text) };
        store.capture(&caller, &request, || NOW).unwrap().event_id
    });
    let numbers = [(0.6_f32, 0.8_f32), (0.28, 0.96)];
    let updates = ids.iter().zip(numbers).map(|(event_id, (x, y))| {
        let sequence = store.event_revision(tenant, *event_id).unwrap().unwrap();
        let vector = Embedded::Vector(UnitVector::new(vec![x, y]).unwrap());
        VectorUpdate { event_id: *event_id, embedded: Some((sequence, vector)) }
    });
    store.store_vectors(&set, tenant, 2, &updates.collect::<Vec<_>>()).unwrap();
    let mut fact = from(ids[0], record(json!("v5Kd9Wq3"), ALWAYS));
    fact.claim.subject = "n3Xs6Lc1".into();
    send(&store, &caller, &fact, 10);
    fact.change = correct(Some(json!("m2Pb4Tj8")), span(5, 9), 1).change;
    send(&store, &caller, &fact, 20);
    let secrets = ["q8Zr2Hf4", "v5Kd9Wq3", "n3Xs6Lc1", "m2Pb4Tj8", "r7Gy5Nd2"];
    let vector = [0.6_f32, 0.8].map(f32::to_le_bytes).concat();
    // Reopening writes all of it to files that only a rewriting can replace.
    drop(store);
    let store = Store::open(dir.path(), options()).unwrap();
    let set = store.vector_set(&space).unwrap();
    let left = |private: &[u8]| files_with(dir.path(), private);
    let private = || secrets.iter().map(|secret| secret.as_bytes()).chain([vector.as_slice()]);
    for private in private() {
        assert_ne!(left(private), Vec::<String>::new(), "or this test would show nothing");
    }
    erase(&store, &caller, &ids[..1]);
    purge(&store);
    assert!(rewrite(&store).unwrap());
    for private in private() {
        assert_eq!(left(private), Vec::<String>::new());
    }
    assert_ne!(files_with(dir.path(), b"kept-7Hw"), [] as [std::string::String; 0]);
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
            assert!(rewrite(&store).unwrap());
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
fn v10a_10_vectors_of_a_dropped_set_leave_the_files_too() {
    drop_and_erase(false);
}

#[test]
fn v10a_10_18_so_do_those_that_an_earlier_version_dropped() {
    drop_and_erase(true);
}

fn drop_and_erase(by_earlier_version: bool) {
    let dir = tempfile::tempdir().unwrap();
    let options = || Options { vectors: true, ..Options::default() };
    let store = Store::open(dir.path(), options()).unwrap();
    let caller = eraser(&store, "t");
    let tenant = caller.tenant();
    // There is no other set whose range could cover its file.
    let space = VectorSpace { model: "old".into(), version: "1".into(), dimension: 2 };
    let set = store.vector_set(&space).unwrap();
    let event_id = capture(&store, &caller, "one");
    let sequence = store.event_revision(tenant, event_id).unwrap().unwrap();
    let vector = Embedded::Vector(UnitVector::new(vec![0.6, 0.8]).unwrap());
    let update = VectorUpdate { event_id, embedded: Some((sequence, vector)) };
    store.store_vectors(&set, tenant, 2, &[update]).unwrap();
    // Reopening writes it to a file.
    drop(store);
    let store = Store::open(dir.path(), options()).unwrap();
    store.drop_vector_set(&set).unwrap();
    let store = if by_earlier_version {
        drop(store);
        let path = dir.path().join("db");
        let families = rocksdb::DB::list_cf(&rocksdb::Options::default(), &path).unwrap();
        let database = rocksdb::DB::open_cf(&rocksdb::Options::default(), &path, families).unwrap();
        database.delete_cf(database.cf_handle("meta").unwrap(), b"newest_vector_set").unwrap();
        drop(database);
        Store::open(dir.path(), options()).unwrap()
    } else {
        store
    };
    let numbers = [0.6_f32, 0.8].map(f32::to_le_bytes).concat();
    assert_ne!(files_with(dir.path(), &numbers), Vec::<String>::new());
    erase(&store, &caller, &[event_id]);
    purge(&store);
    assert!(rewrite(&store).unwrap());
    assert_eq!(files_with(dir.path(), &numbers), Vec::<String>::new());
}

#[test]
fn v10a_10_an_erasure_waits_for_a_replaced_file_but_not_for_a_later_one() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = eraser(&store, "t");
    erase(&store, &caller, &[capture(&store, &caller, "one")]);
    purge(&store);
    // As if a read still used it.
    let kept = dir.path().join("db/000001.sst");
    std::fs::write(&kept, "erased").unwrap();
    let erasures = store.unfinished_erasures().unwrap();
    let replaced = store.rewrite_files(&erasures).unwrap().unwrap();
    assert!(!store.replaced_files_gone(&replaced).unwrap());
    // One that is made later cannot have anything of it.
    std::fs::write(dir.path().join("db/000002.sst"), "other").unwrap();
    std::fs::remove_file(kept).unwrap();
    assert!(store.replaced_files_gone(&replaced).unwrap());
    // Writes go on, and the log is still checked.
    capture(&store, &caller, "two");
}

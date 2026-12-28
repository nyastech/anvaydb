//! Searches while a write to the same scope is under way.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use anvay_storage::{Embedded, FaultPoint, Identity, Options, Store, UnitVector, VectorUpdate};
use tempfile::tempdir;
use uuid::Uuid;

use crate::support::{login, request, tenant_with_access};
use crate::{ENOUGH, ONE, Random, add, capture, open, set};

/// A write that waits at a point of its commit.
struct Held {
    is_next: Arc<AtomicBool>,
    arrival: mpsc::Receiver<()>,
    release: mpsc::Sender<()>,
}

fn held(point: FaultPoint) -> (Options, Held) {
    let is_next = Arc::new(AtomicBool::new(false));
    let (reached, arrival) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let (hook, released) = (Arc::clone(&is_next), Mutex::new(released));
    let fault = move |at| {
        if at == point && hook.swap(false, Ordering::AcqRel) {
            reached.send(()).unwrap();
            released.lock().unwrap().recv().unwrap();
        }
        Ok(())
    };
    let options = Options {
        vectors: true,
        copies: Some(ENOUGH),
        fault: Some(Box::new(fault)),
        ..Options::default()
    };
    (options, Held { is_next, arrival, release })
}

/// Searches a scope for the first time while a write to it has reached the copies, but not
/// yet the store.
fn search_during_a_write(is_removal: bool) {
    let dir = tempdir().unwrap();
    let store = open(dir.path(), None);
    tenant_with_access(&store, "token");
    let caller = login(&store, "token");
    let mut random = Random(21);
    let ids: Vec<_> = (0..30).map(|_| add(&store, &caller, random.vector()).0).collect();
    let (id, sequence) = capture(&store, &caller);
    drop(store);

    let (options, held) = held(FaultPoint::BeforeCommit);
    let store = Store::open(dir.path(), options).unwrap();
    let (set, scope) = (set(&store), request("").scope);
    let target = UnitVector::new(random.vector()).unwrap();
    let ask = || {
        let nearest = store.nearest(&set, caller.tenant(), &scope, &target, 50, -2.0).unwrap();
        nearest.found.iter().map(|near| near.event_id).collect::<Vec<_>>()
    };
    let new = Some((sequence, Embedded::Vector(target.clone())));
    let (id, embedded) = if is_removal { (ids[0], None) } else { (id, new) };
    let update = VectorUpdate { event_id: id, embedded };
    held.is_next.store(true, Ordering::Release);
    thread::scope(|threads| {
        // Gone if this panics, or the write would wait for good.
        let held = held;
        let write =
            threads.spawn(|| store.store_vectors(&set, caller.tenant(), sequence, &[update]));
        held.arrival.recv().unwrap();
        let before = ask();
        held.release.send(()).unwrap();
        write.join().unwrap().unwrap();
        assert_eq!(before.len(), 30);
        assert_eq!(before.contains(&id), is_removal);
    });
    // The first of these makes a copy, and the others use it.
    let left = if is_removal { 29 } else { 31 };
    for _ in 0..3 {
        let found = ask();
        assert_eq!((found.len(), found.contains(&id)), (left, !is_removal));
    }
    assert_eq!(store.copied_vectors().bytes, left * ONE);
}

#[test]
fn v06b_05_a_write_under_way_is_not_lost_to_a_copy_that_begins() {
    search_during_a_write(false);
    search_during_a_write(true);
}

/// A write that changes which two events are the nearest.
struct Swap {
    caller: Identity,
    target: UnitVector,
    updates: Vec<VectorUpdate>,
    sequence: u64,
    before: Vec<Uuid>,
    after: Vec<Uuid>,
}

fn sorted(mut ids: Vec<Uuid>) -> Vec<Uuid> {
    ids.sort_unstable();
    ids
}

/// One of the nearest is removed and one is skipped. One that was far away comes near, and one
/// is new.
fn prepare(store: &Store) -> Swap {
    tenant_with_access(store, "token");
    let caller = login(store, "token");
    let mut random = Random(31);
    let target = random.vector();
    let [removed, skipped] = [(); 2].map(|()| add(store, &caller, target.clone()).0);
    let moved = add(store, &caller, target.iter().map(|number| -number).collect()).0;
    for _ in 0..60 {
        add(store, &caller, random.vector());
    }
    let (added, sequence) = capture(store, &caller);
    let now = |id| store.event_revision(caller.tenant(), id).unwrap().unwrap();
    let target = UnitVector::new(target).unwrap();
    let near = || Embedded::Vector(target.clone());
    let update = |event_id, embedded| VectorUpdate { event_id, embedded };
    let updates = vec![
        update(removed, None),
        update(moved, Some((now(moved), near()))),
        update(skipped, Some((now(skipped), Embedded::Skipped))),
        update(added, Some((sequence, near()))),
    ];
    let (before, after) = (sorted(vec![removed, skipped]), sorted(vec![moved, added]));
    Swap { caller, target, updates, sequence, before, after }
}

/// Searches with a copy while a write waits at this point. The result has to be what the store
/// has then, whatever the copy says already.
fn search_with_a_copy_during_a_write(point: FaultPoint) {
    let dir = tempdir().unwrap();
    let Swap { caller, target, updates, sequence, before, after } =
        prepare(&open(dir.path(), None));
    let (options, held) = held(point);
    let store = Store::open(dir.path(), options).unwrap();
    let set = set(&store);
    let ask = || {
        let scope = request("").scope;
        let nearest = store.nearest(&set, caller.tenant(), &scope, &target, 2, -2.0).unwrap();
        let ids = nearest.found.iter().map(|near| near.event_id).collect();
        (sorted(ids), nearest.skipped)
    };
    // The first makes the copy.
    ask();
    assert_eq!(ask(), (before.clone(), false));
    let copied = store.copied_vectors();
    held.is_next.store(true, Ordering::Release);
    thread::scope(|threads| {
        // Gone if this panics, or the write would wait for good.
        let held = held;
        let write =
            threads.spawn(|| store.store_vectors(&set, caller.tenant(), sequence, &updates));
        held.arrival.recv().unwrap();
        let (found, skipped) = ask();
        held.release.send(()).unwrap();
        write.join().unwrap().unwrap();
        let is_written = point == FaultPoint::AfterCommit;
        assert_eq!(found, if is_written { after.clone() } else { before });
        assert_eq!(skipped, is_written);
    });
    assert_eq!(ask(), (after, true));
    // The copy could tell each time.
    let now = store.copied_vectors();
    assert_eq!((now.searches, now.declined), (copied.searches + 2, copied.declined));
}

#[test]
fn v06b_05_a_search_during_a_write_finds_what_the_store_has() {
    search_with_a_copy_during_a_write(FaultPoint::BeforeCommit);
    search_with_a_copy_during_a_write(FaultPoint::AfterCommit);
}

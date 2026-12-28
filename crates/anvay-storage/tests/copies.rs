//! Copies of vectors in memory make searches faster and change nothing else.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod support;

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use anvay_core::{Action, CaptureRequest, ScopePath};
use anvay_storage::{
    Copies, Embedded, FaultPoint, Identity, Near, Options, Store, StoreError, UnitVector,
    VectorSet, VectorSpace, VectorUpdate,
};
use support::{NOW, login, request, tenant_with_access};
use tempfile::tempdir;
use uuid::Uuid;

const DIMENSION: usize = 150;
const ENOUGH: Copies = Copies { bytes: 1 << 20, smallest: 8, keep: Duration::from_secs(60) };
/// What a copy of one vector takes.
const ONE: usize = DIMENSION + 80;

fn open(dir: &Path, copies: Option<Copies>) -> Store {
    Store::open(dir, Options { vectors: true, copies, ..Options::default() }).unwrap()
}

fn set(store: &Store) -> VectorSet {
    let space = VectorSpace { model: "test".into(), version: "1".into(), dimension: DIMENSION };
    store.vector_set(&space).unwrap()
}

struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 >> 20).unwrap() % limit
    }

    fn number(&mut self) -> f32 {
        f32::from(u16::try_from(self.below(65_536)).unwrap()) / 32_768.0 - 1.0
    }

    /// In one of three directions, with a little or much of its own. Some are equal, some
    /// differ by less than a copy can tell, and some have one very large number.
    fn vector(&mut self) -> Vec<f32> {
        let mut center = Self(1 + self.below(3) as u64);
        let own: f32 = [0.0, 1e-5, 1e-3, 0.3, 3.0][self.below(5)];
        let mut vector: Vec<_> =
            (0..DIMENSION).map(|_| own.mul_add(self.number(), center.number())).collect();
        if self.below(10) == 0 {
            vector[7] = 40.0;
        }
        vector
    }
}

fn capture(store: &Store, caller: &Identity) -> (Uuid, u64) {
    let request = CaptureRequest { idempotency_key: None, ..request("Rejected.") };
    let id = store.capture(caller, &request, || NOW).unwrap().event_id;
    (id, store.event_revision(caller.tenant(), id).unwrap().unwrap())
}

fn embed(store: &Store, caller: &Identity, event_id: Uuid, sequence: u64, embedded: Embedded) {
    let update = VectorUpdate { event_id, embedded: Some((sequence, embedded)) };
    store.store_vectors(&set(store), caller.tenant(), sequence, &[update]).unwrap();
}

fn add(store: &Store, caller: &Identity, vector: Vec<f32>) -> (Uuid, u64) {
    let (id, sequence) = capture(store, caller);
    embed(store, caller, id, sequence, Embedded::Vector(UnitVector::new(vector).unwrap()));
    (id, sequence)
}

/// Removes an event, and then its vector, as following the change log does.
fn remove(store: &Store, caller: &Identity, event_id: Uuid) {
    let tenant = caller.tenant();
    store.remove_event(tenant, event_id).unwrap();
    let position = store.newest_change(tenant).unwrap();
    let update = VectorUpdate { event_id, embedded: None };
    store.store_vectors(&set(store), tenant, position, &[update]).unwrap();
}

fn nearest(
    store: &Store, caller: &Identity, query: &[f32], limit: usize, minimum: f32,
) -> (Vec<Near>, bool) {
    let (scope, query) = (request("").scope, UnitVector::new(query.to_vec()).unwrap());
    let nearest =
        store.nearest(&set(store), caller.tenant(), &scope, &query, limit, minimum).unwrap();
    (nearest.found, nearest.skipped)
}

/// Ends the other threads, also if this one fails.
struct Ends<'a>(&'a AtomicBool);

impl Drop for Ends<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Adds, replaces, removes and skips events.
fn change(store: &Store, caller: &Identity, random: &mut Random, present: &mut Vec<Uuid>) {
    let choice = random.below(10);
    if choice < 5 || present.is_empty() {
        present.push(add(store, caller, random.vector()).0);
        return;
    }
    let place = random.below(present.len());
    let id = present[place];
    if choice < 7 {
        present.swap_remove(place);
        remove(store, caller, id);
        return;
    }
    let content = request("Accepted.").content;
    store.replace_event(caller.tenant(), id, content).unwrap();
    let sequence = store.event_revision(caller.tenant(), id).unwrap().unwrap();
    let vector = Embedded::Vector(UnitVector::new(random.vector()).unwrap());
    let embedded = if choice == 7 { Embedded::Skipped } else { vector };
    embed(store, caller, id, sequence, embedded);
}

#[test]
fn v06b_01_a_copy_that_follows_changes_gives_the_same_results_as_all_vectors() {
    let dir = tempdir().unwrap();
    let (mut random, mut present) = (Random(77), Vec::new());
    let [mut searches, mut declined] = [0; 2];
    tenant_with_access(&support::open(dir.path()), "token");
    for round in 0..8 {
        let store = open(dir.path(), Some(ENOUGH));
        let caller = login(&store, "token");
        while present.len() < 20 {
            change(&store, &caller, &mut random, &mut present);
        }
        // This makes the copy, which has to follow everything after it.
        nearest(&store, &caller, &random.vector(), 1, -2.0);
        assert_eq!(store.copied_vectors().scopes, 1);
        for _ in 0..90 {
            change(&store, &caller, &mut random, &mut present);
        }
        let mut asked = Vec::new();
        for _ in 0..40 {
            let query = random.vector();
            for (limit, minimum) in [(0, 0.0), (1, -2.0), (5, 0.0), (9, 0.9), (500, -2.0)] {
                let found = nearest(&store, &caller, &query, limit, minimum);
                asked.push((query.clone(), limit, minimum, found));
            }
        }
        let copied = store.copied_vectors();
        assert_eq!(copied.scopes, 1, "{round}");
        searches += copied.searches;
        declined += copied.declined;
        drop(store);
        let store = open(dir.path(), None);
        for (query, limit, minimum, found) in asked {
            let expected = nearest(&store, &caller, &query, limit, minimum);
            assert_eq!(found, expected, "{round} {limit} {minimum}");
        }
        assert_eq!(store.copied_vectors(), anvay_storage::Copied::default());
    }
    // Otherwise this shows nothing about one of the two ways.
    assert!(searches > 300 && declined > 100, "{searches} {declined}");
}

#[test]
fn v06b_02_searches_during_changes_miss_nothing_and_invent_nothing() {
    let dir = tempdir().unwrap();
    let store = open(dir.path(), Some(ENOUGH));
    tenant_with_access(&store, "token");
    let caller = login(&store, "token");
    let mut random = Random(5);
    let mut target = random.vector();
    // Those that stay are the nearest by far.
    let mut stay: Vec<_> = (0..4).map(|_| add(&store, &caller, target.clone()).0).collect();
    stay.sort_unstable_by(|a, b| b.cmp(a));
    for _ in 0..60 {
        add(&store, &caller, random.vector().iter().map(|number| number + 2.0).collect());
    }
    target[0] += 0.001;
    let is_done = AtomicBool::new(false);
    thread::scope(|threads| {
        for _ in 0..3 {
            threads.spawn(|| {
                while !is_done.load(Ordering::Acquire) {
                    let (found, _) = nearest(&store, &caller, &target, 6, -2.0);
                    let ids: Vec<_> = found.iter().map(|near| near.event_id).collect();
                    assert_eq!(ids[..4], stay);
                    assert_eq!(ids.len(), 6);
                }
            });
        }
        let _ends = Ends(&is_done);
        for n in 0..150 {
            let vector: Vec<_> = random.vector().iter().map(|number| number + 2.0).collect();
            let (id, sequence) = add(&store, &caller, vector);
            if n % 2 == 0 {
                remove(&store, &caller, id);
                let (found, _) = nearest(&store, &caller, &target, 500, -2.0);
                assert!(found.iter().all(|near| near.event_id != id));
            } else {
                // Found at once, since it is stored.
                let (found, _) = nearest(&store, &caller, &target, 500, -2.0);
                assert!(found.iter().any(|near| (near.event_id, near.sequence) == (id, sequence)));
            }
        }
    });
    assert!(store.copied_vectors().searches > 0);
}

#[test]
fn v06b_03_copies_stay_within_their_memory_and_go_with_what_they_copy() {
    let dir = tempdir().unwrap();
    let store = open(dir.path(), Some(Copies { bytes: 30 * ONE, smallest: 20, ..ENOUGH }));
    tenant_with_access(&store, "token");
    let caller = login(&store, "token");
    let mut random = Random(9);
    let ask = |store: &Store, random: &mut Random| {
        nearest(store, &caller, &random.vector(), 1, -2.0);
        store.copied_vectors()
    };
    for _ in 0..19 {
        add(&store, &caller, random.vector());
    }
    assert_eq!(ask(&store, &mut random).scopes, 0, "it is too small");
    let last = add(&store, &caller, random.vector()).0;
    assert_eq!(ask(&store, &mut random).bytes, 20 * ONE);
    remove(&store, &caller, last);
    assert_eq!(store.copied_vectors().bytes, 19 * ONE);
    for _ in 0..12 {
        add(&store, &caller, random.vector());
        let copied = store.copied_vectors();
        assert!(copied.bytes <= 30 * ONE);
    }
    // It has grown too large, and a search does not copy it again.
    assert_eq!(ask(&store, &mut random).scopes, 0);
    drop(store);

    let store = open(dir.path(), Some(ENOUGH));
    assert_eq!(ask(&store, &mut random).scopes, 1);
    let old = set(&store);
    store.drop_vector_set(&old).unwrap();
    assert_eq!(store.copied_vectors().scopes, 0);
    let scope = ScopePath::parse(request("").scope.as_str()).unwrap();
    let query = UnitVector::new(random.vector()).unwrap();
    let left = store.nearest(&old, caller.tenant(), &scope, &query, 9, -2.0).unwrap();
    assert_eq!(left.found, []);
}

#[test]
fn v06b_04_a_failed_write_leaves_no_copy() {
    for point in [FaultPoint::BeforeCommit, FaultPoint::AfterCommit] {
        let dir = tempdir().unwrap();
        let store = open(dir.path(), None);
        tenant_with_access(&store, "token");
        let caller = login(&store, "token");
        let mut random = Random(3);
        let ids: Vec<_> = (0..30).map(|_| add(&store, &caller, random.vector()).0).collect();
        drop(store);
        let fails = Arc::new(AtomicBool::new(false));
        let hook = Arc::clone(&fails);
        let fault = move |at| {
            let is_now = at == point && hook.load(Ordering::Acquire);
            if is_now { Err(StoreError::Inconsistent("test")) } else { Ok(()) }
        };
        let options = Options {
            vectors: true,
            copies: Some(ENOUGH),
            fault: Some(Box::new(fault)),
            ..Options::default()
        };
        let store = Store::open(dir.path(), options).unwrap();
        let (set, scope) = (set(&store), request("").scope);
        let query = UnitVector::new(random.vector()).unwrap();
        let ask = || store.nearest(&set, caller.tenant(), &scope, &query, 50, -2.0).unwrap().found;
        assert_eq!(ask().len(), 30);
        assert_eq!(store.copied_vectors().scopes, 1);
        fails.store(true, Ordering::Release);
        let gone = VectorUpdate { event_id: ids[0], embedded: None };
        assert!(store.store_vectors(&set, caller.tenant(), 99, &[gone]).is_err());
        assert_eq!(store.copied_vectors().scopes, 0);
        let left = if point == FaultPoint::BeforeCommit { 30 } else { 29 };
        // The first makes a new copy, and the second uses it.
        assert_eq!([ask().len(), ask().len()], [left; 2]);
    }
}

fn capture_in(store: &Store, caller: &Identity, scope: &ScopePath, random: &mut Random) {
    let request =
        CaptureRequest { idempotency_key: None, scope: scope.clone(), ..request("Rejected.") };
    let id = store.capture(caller, &request, || NOW).unwrap().event_id;
    let sequence = store.event_revision(caller.tenant(), id).unwrap().unwrap();
    let vector = UnitVector::new(random.vector()).unwrap();
    embed(store, caller, id, sequence, Embedded::Vector(vector));
}

#[test]
fn v06b_03_a_copy_in_use_does_not_make_room_and_an_idle_one_only_if_that_helps() {
    let dir = tempdir().unwrap();
    let mut random = Random(11);
    let scopes = ["a", "b", "c"]
        .map(|name| ScopePath::parse(&format!("{}/{name}:x", request("").scope.as_str())).unwrap());
    let store = open(dir.path(), None);
    let tenant = tenant_with_access(&store, "token");
    for scope in &scopes {
        store
            .put_grant(tenant, &support::grant("agent:one", scope.as_str(), Action::Capture))
            .unwrap();
    }
    let caller = login(&store, "token");
    for (scope, count) in scopes.iter().zip([10, 15, 20]) {
        for _ in 0..count {
            capture_in(&store, &caller, scope, &mut random);
        }
    }
    drop(store);
    let query = UnitVector::new(random.vector()).unwrap();
    let keep = Duration::from_millis(300);
    let store = open(dir.path(), Some(Copies { bytes: 26 * ONE, smallest: 8, keep }));
    let set = set(&store);
    let ask = |scope: &ScopePath| {
        let before = store.copied_vectors();
        store.nearest(&set, tenant, scope, &query, 1, -2.0).unwrap();
        let after = store.copied_vectors();
        (after.bytes / ONE, after.searches + after.declined > before.searches + before.declined)
    };
    let [a, b, c] = &scopes;
    assert_eq!([ask(a), ask(b)], [(10, false), (25, false)]);
    assert_eq!([ask(a), ask(b)], [(25, true), (25, true)]);
    assert_eq!(ask(c), (25, false), "both are in use");
    thread::sleep(keep);
    assert_eq!(ask(b), (25, true));
    // Without the first alone, there would still be too little room.
    assert_eq!(ask(c), (25, false));
    thread::sleep(keep);
    assert_eq!(ask(c), (20, false));
    assert_eq!(ask(c), (20, true));
}

/// A write that waits just before it reaches the store.
struct Held {
    is_next: Arc<AtomicBool>,
    arrival: mpsc::Receiver<()>,
    release: mpsc::Sender<()>,
}

fn held() -> (Options, Held) {
    let is_next = Arc::new(AtomicBool::new(false));
    let (reached, arrival) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let (hook, released) = (Arc::clone(&is_next), Mutex::new(released));
    let fault = move |at| {
        if at == FaultPoint::BeforeCommit && hook.swap(false, Ordering::AcqRel) {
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

    let (options, held) = held();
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

#[test]
fn v06b_05_a_search_that_meets_a_change_compares_with_all_vectors() {
    let dir = tempdir().unwrap();
    let store = open(dir.path(), None);
    tenant_with_access(&store, "token");
    let caller = login(&store, "token");
    let mut random = Random(31);
    let target = UnitVector::new(random.vector()).unwrap();
    let far = random.vector().iter().map(|number| number + 5.0).collect::<Vec<_>>();
    let (id, old) = add(&store, &caller, far);
    for _ in 0..30 {
        add(&store, &caller, random.vector());
    }
    store.replace_event(caller.tenant(), id, request("Accepted.").content).unwrap();
    let new = store.event_revision(caller.tenant(), id).unwrap().unwrap();
    drop(store);

    let (options, held) = held();
    let store = Store::open(dir.path(), options).unwrap();
    let (set, scope) = (set(&store), request("").scope);
    let find = || {
        let found = store.nearest(&set, caller.tenant(), &scope, &target, 50, -2.0).unwrap().found;
        found.iter().find(|near| near.event_id == id).unwrap().sequence
    };
    assert_eq!([find(), find()], [old; 2]);
    let before = store.copied_vectors();
    let embedded = Some((new, Embedded::Vector(target.clone())));
    let update = VectorUpdate { event_id: id, embedded };
    held.is_next.store(true, Ordering::Release);
    thread::scope(|threads| {
        let write = threads.spawn(|| store.store_vectors(&set, caller.tenant(), new, &[update]));
        held.arrival.recv().unwrap();
        // The copy has the new vector already, and the store still the old one.
        let one = store.nearest(&set, caller.tenant(), &scope, &target, 1, -2.0).unwrap().found;
        assert!(one[0].event_id != id || one[0].sequence == old);
        held.release.send(()).unwrap();
        write.join().unwrap().unwrap();
    });
    assert_eq!(store.copied_vectors().declined, before.declined + 1);
    assert_eq!(find(), new);
}

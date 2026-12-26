//! Vectors next to the events they were made from.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod support;

use std::path::Path;

use anvay_core::{Action, CaptureRequest, Content, ScopePath};
use anvay_storage::{
    Embedded, Identity, Options, Store, StoreError, UnitVector, VectorSet, VectorSpace,
    VectorUpdate,
};
use support::{NOW, grant, login, open, request, tenant_with_access};
use tempfile::tempdir;
use uuid::Uuid;

const DIMENSION: usize = 19;

fn with_vectors(dir: &Path) -> Store {
    Store::open(dir, Options { vectors: true, ..Options::default() }).unwrap()
}

fn space(version: &str) -> VectorSpace {
    VectorSpace { model: "test".into(), version: version.into(), dimension: DIMENSION }
}

/// Unrelated numbers for every seed. Equal seeds make ties.
fn numbers(seed: usize) -> Vec<f32> {
    let mut state = u32::try_from(seed).unwrap().wrapping_mul(2_654_435_761) | 1;
    let next = |_| {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        f32::from(u16::try_from(state >> 16).unwrap()) / 65_536.0 - 0.5
    };
    (0..DIMENSION).map(next).collect()
}

/// Cosine similarity to the fifth place, which is more exact than ties need.
#[allow(clippy::cast_possible_truncation)]
fn rounded(cosine: f64) -> i64 {
    (cosine * 1e5).round() as i64
}

/// Written without any code of the store: every similar event, best first.
fn reference(all: &[(Uuid, Vec<f32>)], query: &[f32]) -> Vec<(i64, Uuid)> {
    let product = |a: &[f32], b: &[f32]| -> f64 {
        a.iter().zip(b).map(|(a, b)| f64::from(*a) * f64::from(*b)).sum()
    };
    let length = |v: &[f32]| product(v, v).sqrt();
    let cosine = |v: &[f32]| rounded(product(query, v) / length(query) / length(v));
    let mut expected: Vec<_> = all.iter().map(|(id, v)| (cosine(v), *id)).collect();
    expected.retain(|(cosine, _)| *cosine > 0);
    expected.sort_unstable_by(|a, b| b.cmp(a));
    expected
}

fn capture(store: &Store, caller: &Identity) -> (Uuid, u64) {
    let request = CaptureRequest { idempotency_key: None, ..request("Rejected.") };
    let id = store.capture(caller, &request, || NOW).unwrap().event_id;
    (id, store.event_revision(caller.tenant(), id).unwrap().unwrap())
}

fn vector(event_id: Uuid, sequence: u64, numbers: Vec<f32>) -> VectorUpdate {
    let vector = Embedded::Vector(UnitVector::new(numbers).unwrap());
    VectorUpdate { event_id, embedded: Some((sequence, vector)) }
}

fn found(store: &Store, set: &VectorSet, caller: &Identity, query: Vec<f32>) -> Vec<Uuid> {
    let (scope, query) = (request("").scope, UnitVector::new(query).unwrap());
    let nearest = store.nearest(set, caller.tenant(), &scope, &query, 9, -2.0).unwrap();
    nearest.found.iter().map(|near| near.event_id).collect()
}

#[test]
fn only_vectors_with_a_direction_are_accepted() {
    for bad in [vec![], vec![0.0; 3], vec![1.0, f32::NAN], vec![f32::INFINITY, 1.0]] {
        assert_eq!(UnitVector::new(bad), None);
    }
    // Their squares do not fit an f32.
    for extreme in [f32::MAX, f32::MIN_POSITIVE] {
        assert_eq!(UnitVector::new(vec![extreme; 4]), UnitVector::new(vec![1.0; 4]));
    }
}

#[test]
fn v06a_02_search_equals_an_independent_one_over_all_vectors() {
    let dir = tempdir().unwrap();
    let store = with_vectors(dir.path());
    tenant_with_access(&store, "token");
    let caller = login(&store, "token");
    let set = store.vector_set(&space("1")).unwrap();
    let scope = request("").scope;
    let nearest = |query: &[f32], limit| {
        let query = UnitVector::new(query.to_vec()).unwrap();
        store.nearest(&set, caller.tenant(), &scope, &query, limit, 0.0).unwrap().found
    };
    assert_eq!(nearest(&numbers(2), 10), []);
    let mut all = Vec::new();
    for n in 0..120 {
        let (id, sequence) = capture(&store, &caller);
        let vector = vector(id, sequence, numbers(n % 40 + 1));
        store.store_vectors(&set, caller.tenant(), sequence, &[vector]).unwrap();
        all.push((id, numbers(n % 40 + 1)));
        if n == 0 {
            assert_eq!(nearest(&numbers(1), 10).len(), 1);
        }
    }
    let mut ties = 0;
    for seed in 1..60 {
        let query = numbers(seed);
        let expected = reference(&all, &query);
        ties += expected.windows(2).filter(|pair| pair[0].0 == pair[1].0).count();
        for limit in [0, 1, 7, 70, 500] {
            let found = nearest(&query, limit);
            let found: Vec<_> = found
                .iter()
                .map(|near| (rounded(f64::from(near.similarity)), near.event_id))
                .collect();
            assert_eq!(found, expected[..limit.min(expected.len())], "{seed} {limit}");
        }
    }
    assert!(ties > 100, "{ties}");
}

/// An event of another scope, with the vector that `numbers(1)` looks for.
fn capture_near(store: &Store, caller: &Identity, set: &VectorSet, name: &str) -> Uuid {
    let access = grant("agent:one", name, Action::Capture);
    store.put_grant(caller.tenant(), &access).unwrap();
    let scope = ScopePath::parse(name).unwrap();
    let request = CaptureRequest { scope, idempotency_key: None, ..request("Rejected.") };
    let id = store.capture(caller, &request, || NOW).unwrap().event_id;
    let sequence = store.event_revision(caller.tenant(), id).unwrap().unwrap();
    store
        .store_vectors(set, caller.tenant(), sequence, &[vector(id, sequence, numbers(1))])
        .unwrap();
    id
}

#[test]
fn v06a_03_neighbours_in_other_tenants_scopes_and_sets_are_never_found() {
    let dir = tempdir().unwrap();
    let store = with_vectors(dir.path());
    for token in ["token", "other"] {
        tenant_with_access(&store, token);
    }
    let (caller, other) = (login(&store, "token"), login(&store, "other"));
    let set = store.vector_set(&space("1")).unwrap();
    let next = store.vector_set(&space("2")).unwrap();
    assert_ne!(set, next);
    let (id, sequence) = capture(&store, &caller);
    let far = vector(id, sequence, numbers(3));
    store.store_vectors(&set, caller.tenant(), sequence, &[far]).unwrap();
    let before = found(&store, &set, &caller, numbers(1));
    assert_eq!(before, [id]);

    // Each holds exactly what the query looks for.
    let (foreign, foreign_sequence) = capture(&store, &other);
    let near = vector(foreign, foreign_sequence, numbers(1));
    store.store_vectors(&set, other.tenant(), foreign_sequence, &[near]).unwrap();
    let near = vector(id, sequence, numbers(1));
    store.store_vectors(&next, caller.tenant(), sequence, &[near]).unwrap();
    assert_eq!(found(&store, &set, &caller, numbers(1)), before);
    assert_eq!(found(&store, &set, &other, numbers(1)), [foreign]);

    // Names that start alike or lie below one another, each as near and as far.
    let own = request("").scope;
    let names = ["", "x", "x/ws:y", "/ws:x"].map(|end| format!("{}{end}", own.as_str()));
    let mut events = vec![id];
    for name in &names[1..] {
        events.push(capture_near(&store, &caller, &set, name));
    }
    let query = UnitVector::new(numbers(1)).unwrap();
    for (name, id) in names.iter().zip(events) {
        let scope = ScopePath::parse(name).unwrap();
        let nearest = store.nearest(&set, caller.tenant(), &scope, &query, 9, -2.0).unwrap();
        let found: Vec<_> = nearest.found.iter().map(|near| near.event_id).collect();
        assert_eq!(found, [id], "{name}");
    }
}

#[test]
fn an_event_has_at_most_one_vector_and_only_of_its_present_content() {
    let dir = tempdir().unwrap();
    let store = with_vectors(dir.path());
    tenant_with_access(&store, "token");
    let caller = login(&store, "token");
    let tenant = caller.tenant();
    let set = store.vector_set(&space("1")).unwrap();
    let (id, first) = capture(&store, &caller);
    let old = vector(id, first, numbers(1));
    store.store_vectors(&set, tenant, first, std::slice::from_ref(&old)).unwrap();
    assert_eq!(store.vector_entries(&set, tenant).unwrap(), [(id, first)]);

    let content = Content::Text { text: "Accepted.".into() };
    let second = store.replace_event(tenant, id, content).unwrap();
    // The text changed while it was at the provider.
    store.store_vectors(&set, tenant, first, &[old]).unwrap();
    assert_eq!(store.vector_entries(&set, tenant).unwrap(), []);
    let new = vector(id, second, numbers(2));
    store.store_vectors(&set, tenant, second, &[new.clone(), new]).unwrap();
    assert_eq!(store.vector_entries(&set, tenant).unwrap(), [(id, second)]);

    let gone = store.remove_event(tenant, id).unwrap();
    let removal = VectorUpdate { event_id: id, embedded: None };
    store.store_vectors(&set, tenant, gone, &[removal]).unwrap();
    assert_eq!(store.vector_entries(&set, tenant).unwrap(), []);
    assert_eq!(found(&store, &set, &caller, numbers(2)), Vec::<Uuid>::new());
    assert_eq!(store.vector_position(&set, tenant).unwrap(), gone);
}

#[test]
fn a_skipped_event_is_reported_and_a_wrong_dimension_stores_nothing() {
    let dir = tempdir().unwrap();
    let store = with_vectors(dir.path());
    tenant_with_access(&store, "token");
    let caller = login(&store, "token");
    let set = store.vector_set(&space("1")).unwrap();
    let ((good, first), (refused, second)) = (capture(&store, &caller), capture(&store, &caller));
    let good = vector(good, first, numbers(1));
    let short = vector(refused, second, vec![1.0; DIMENSION - 1]);
    let wrong = store.store_vectors(&set, caller.tenant(), second, &[good.clone(), short]);
    assert!(matches!(wrong, Err(StoreError::Inconsistent(_))));
    assert_eq!(store.vector_position(&set, caller.tenant()).unwrap(), 0);

    let skipped = VectorUpdate { event_id: refused, embedded: Some((second, Embedded::Skipped)) };
    store.store_vectors(&set, caller.tenant(), second, &[good, skipped]).unwrap();
    let query = UnitVector::new(numbers(1)).unwrap();
    let scope = request("").scope;
    let nearest = store.nearest(&set, caller.tenant(), &scope, &query, 9, -2.0).unwrap();
    assert!(nearest.skipped);
    assert_eq!(nearest.found.len(), 1);
}

#[test]
fn vectors_can_be_added_to_an_old_store_and_dropped_by_set() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    tenant_with_access(&store, "token");
    let event = capture(&store, &login(&store, "token"));
    drop(store);
    let store = with_vectors(dir.path());
    let caller = login(&store, "token");
    let sets = ["1", "2"].map(|version| store.vector_set(&space(version)).unwrap());
    for set in &sets {
        let vector = vector(event.0, event.1, numbers(1));
        store.store_vectors(set, caller.tenant(), event.1, &[vector]).unwrap();
    }
    store.drop_vector_set(&sets[0]).unwrap();
    assert!(store.store_vectors(&sets[0], caller.tenant(), 1, &[]).is_err());
    drop(store);
    // Opened without a provider, they stay where they are.
    let store = open(dir.path());
    assert_eq!(store.vector_sets().unwrap(), sets[1..]);
    assert_eq!(store.vector_entries(&sets[0], caller.tenant()).unwrap(), []);
    assert_eq!(store.vector_position(&sets[0], caller.tenant()).unwrap(), 0);
    assert_eq!(store.vector_entries(&sets[1], caller.tenant()).unwrap(), [event]);
    assert_eq!(store.vector_set(&space("2")).unwrap(), sets[1]);
}

#[test]
fn a_dropped_set_never_becomes_another_one() {
    let dir = tempdir().unwrap();
    let store = with_vectors(dir.path());
    tenant_with_access(&store, "token");
    let (event_id, sequence) = capture(&store, &login(&store, "token"));
    let old = store.vector_set(&space("1")).unwrap();
    store.drop_vector_set(&old).unwrap();
    drop(store);
    let store = with_vectors(dir.path());
    let tenant = login(&store, "token").tenant();
    let new = store.vector_set(&space("2")).unwrap();
    let update = || [vector(event_id, sequence, numbers(1))];
    assert!(store.store_vectors(&old, tenant, sequence, &update()).is_err());
    store.store_vectors(&new, tenant, sequence, &update()).unwrap();
    store.drop_vector_set(&old).unwrap();
    assert_eq!(store.vector_sets().unwrap(), std::slice::from_ref(&new));
    assert_eq!(store.vector_entries(&new, tenant).unwrap(), [(event_id, sequence)]);
    drop(store);
    // Nor in a store that has not kept the newest number so far.
    let (options, path) = (rocksdb::Options::default(), dir.path().join("db"));
    let families = rocksdb::DB::list_cf(&options, &path).unwrap();
    let db = rocksdb::DB::open_cf(&options, &path, families).unwrap();
    db.delete_cf(db.cf_handle("meta").unwrap(), b"newest_vector_set").unwrap();
    drop(db);
    let store = with_vectors(dir.path());
    store.drop_vector_set(&new).unwrap();
    store.vector_set(&space("3")).unwrap();
    for gone in [&old, &new] {
        assert!(store.store_vectors(gone, tenant, sequence, &update()).is_err());
    }
}

//! The change log that search indexes follow.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod support;

use anvay_core::{CaptureRequest, Content};
use anvay_storage::{Change, StoreError};
use support::{NOW, database, login, open, request, tenant_with_access};
use tempfile::tempdir;

/// The stored form of change 1, after the version of the encoding.
const OUTDATED: &[u8] = b"\x011";

fn numbered(key: usize) -> CaptureRequest {
    CaptureRequest { idempotency_key: Some(format!("key-{key}")), ..request("Rejected.") }
}

#[test]
fn every_change_is_logged_once_in_order_with_the_state_it_describes() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let tenant = tenant_with_access(&store, "token");
    let other = tenant_with_access(&store, "other");
    let caller = login(&store, "token");
    let ids = [0, 1].map(|n| store.capture(&caller, &numbered(n), || NOW).unwrap().event_id);
    store.capture(&login(&store, "other"), &numbered(0), || NOW).unwrap();
    let content = Content::Text { text: "Accepted.".into() };
    assert_eq!(store.replace_event(tenant, ids[0], content.clone()).unwrap(), 3);
    assert_eq!(store.remove_event(tenant, ids[1]).unwrap(), 4);

    let expected = [
        Change::Insert { event_id: ids[0] },
        Change::Insert { event_id: ids[1] },
        Change::Replace { event_id: ids[0] },
        Change::Remove { event_id: ids[1] },
    ];
    drop(store);
    let store = open(dir.path());
    let log = store.changes_after(tenant, 0, 9).unwrap();
    assert_eq!(log.iter().map(|entry| entry.sequence).collect::<Vec<_>>(), [1, 2, 3, 4]);
    assert_eq!(log.iter().map(|entry| entry.change).collect::<Vec<_>>(), expected);
    assert_eq!(store.changes_after(tenant, 1, 2).unwrap(), log[1..3]);
    assert_eq!(store.changes_after(tenant, 4, 9).unwrap(), []);
    assert_eq!((store.newest_change(tenant).unwrap(), store.newest_change(other).unwrap()), (4, 1));
    let mut tenants = [tenant, other];
    tenants.sort_unstable();
    assert_eq!(store.tenants().unwrap(), tenants);

    let event = store.event(&caller, ids[0], || NOW).unwrap().unwrap();
    assert_eq!((event.sequence, event.request.content), (3, content));
    assert_eq!(store.event(&caller, ids[1], || NOW).unwrap(), None);
    assert!(store.remove_event(tenant, ids[1]).is_err(), "it is already gone");
    assert_eq!(store.newest_change(tenant).unwrap(), 4);
}

#[test]
fn stores_from_before_newest_changes_were_kept_by_scope_get_them_when_opened() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let tenant = tenant_with_access(&store, "token");
    for key in 0..3 {
        store.capture(&login(&store, "token"), &numbered(key), || NOW).unwrap();
    }
    drop(store);
    let scope = request("a").scope;
    let mut end = u32::try_from(scope.as_str().len()).unwrap().to_be_bytes().to_vec();
    end.extend(scope.as_str().as_bytes());
    // Missing, as in an old store, then outdated, as if an old build had been used
    // for a while.
    for outdated in [None, Some(OUTDATED)] {
        let db = database(dir.path());
        let events = db.cf_handle("events").unwrap();
        let keys: Vec<_> = db
            .iterator_cf(events, rocksdb::IteratorMode::Start)
            .map(|entry| entry.unwrap().0)
            .filter(|key| key.ends_with(&end))
            .collect();
        assert_eq!(keys.len(), 1);
        match outdated {
            None => db.delete_cf(events, &keys[0]).unwrap(),
            Some(number) => db.put_cf(events, &keys[0], number).unwrap(),
        }
        drop(db);
        let store = open(dir.path());
        assert!(store.scope_changed_after(tenant, &scope, 2).unwrap());
        assert!(!store.scope_changed_after(tenant, &scope, 3).unwrap());
    }
}

#[test]
fn a_gap_in_the_log_is_an_error_and_not_an_end() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let tenant = tenant_with_access(&store, "token");
    for n in 0..3 {
        store.capture(&login(&store, "token"), &numbered(n), || NOW).unwrap();
    }
    drop(store);
    let db = database(dir.path());
    let numbers = [2_u64.to_be_bytes(), 0_u64.to_be_bytes()].concat();
    let key = [&[9], tenant.as_bytes().as_slice(), &numbers].concat();
    let changes = db.cf_handle("changes").unwrap();
    assert!(db.get_cf(changes, &key).unwrap().is_some());
    db.delete_cf(changes, &key).unwrap();
    drop(db);
    let log = open(dir.path()).changes_after(tenant, 0, 9);
    assert!(matches!(log, Err(StoreError::Inconsistent(_))), "{log:?}");
}

#[test]
fn a_scope_never_looks_older_because_a_location_is_lost() {
    // Its marker is right, or outdated as in an old store.
    for (lost, outdated) in [(None, false), (None, true), (Some(b"x"), false), (Some(b"x"), true)] {
        let dir = tempdir().unwrap();
        let store = open(dir.path());
        let tenant = tenant_with_access(&store, "token");
        for key in 0..2 {
            store.capture(&login(&store, "token"), &numbered(key), || NOW).unwrap();
        }
        let last = store.changes_after(tenant, 1, 1).unwrap()[0].change;
        let Change::Insert { event_id } = last else { panic!("not an insert") };
        drop(store);
        let db = database(dir.path());
        let events = db.cf_handle("events").unwrap();
        let key = [&[6], tenant.as_bytes().as_slice(), event_id.as_bytes()].concat();
        assert!(db.get_cf(events, &key).unwrap().is_some());
        match lost {
            None => db.delete_cf(events, &key).unwrap(),
            Some(bytes) => db.put_cf(events, &key, bytes).unwrap(),
        }
        if outdated {
            let marker = [&[16], tenant.as_bytes().as_slice()].concat();
            let found = db.prefix_iterator_cf(events, &marker).next().unwrap().unwrap().0;
            assert!(found.starts_with(&marker));
            db.put_cf(events, found, OUTDATED).unwrap();
        }
        drop(db);
        // The second start must not trust what the first one wrote either.
        for _ in 0..2 {
            let changed = open(dir.path()).scope_changed_after(tenant, &request("a").scope, 1);
            assert!(changed.unwrap(), "{lost:?} {outdated}");
        }
    }
}

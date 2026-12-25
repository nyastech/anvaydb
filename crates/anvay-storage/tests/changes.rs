//! The change log that search indexes follow.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing, clippy::panic)]

mod support;

use std::path::Path;

use anvay_core::{Action, CaptureRequest, Content, ScopePath};
use anvay_storage::{Change, Store, StoreError};
use serde_json::json;
use support::facts::{ALWAYS, record, send};
use support::{NOW, SCOPE, database, grant, login, open, request, tenant_with_access};
use tempfile::tempdir;
use uuid::Uuid;

/// Makes a closed store look as if it is not known yet that the newest changes of a
/// tenant are kept.
fn forget_that_scopes_are_marked(db: &rocksdb::DB, tenant: Uuid) {
    let (meta, key) = (db.cf_handle("meta").unwrap(), [&[24], tenant.as_bytes().as_slice()]);
    assert!(db.get_cf(meta, key.concat()).unwrap().is_some());
    db.delete_cf(meta, key.concat()).unwrap();
}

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
        forget_that_scopes_are_marked(&db, tenant);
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

/// The answers for positions 0 to 4 in scopes "org:demo/ws:a" to "c".
fn changed(store: &Store, tenant: Uuid) -> [usize; 3] {
    ["a", "b", "c"].map(|name| {
        let scope = ScopePath::parse(&format!("org:demo/ws:{name}")).unwrap();
        // The number of positions that it changed after, which all come first.
        let after = |position| store.scope_changed_after(tenant, &scope, position).unwrap();
        let count = (0..5).take_while(|position| after(*position)).count();
        assert!((u64::try_from(count).unwrap()..5).all(|position| !after(position)));
        count
    })
}

fn say(store: &Store, name: &str) {
    let scope = ScopePath::parse(&format!("org:demo/ws:{name}")).unwrap();
    let request = CaptureRequest { scope, idempotency_key: None, ..request("a") };
    store.capture(&login(store, "token"), &request, || NOW).unwrap();
}

/// Damages or removes the location of an event of a closed store, and all markers
/// too if asked.
fn damage(dir: &Path, tenant: Uuid, event_id: Uuid, value: Option<&[u8]>, markers: bool) {
    let db = database(dir);
    let events = db.cf_handle("events").unwrap();
    let key = [&[6], tenant.as_bytes().as_slice(), event_id.as_bytes()].concat();
    assert!(db.get_cf(events, &key).unwrap().is_some());
    match value {
        None => db.delete_cf(events, &key).unwrap(),
        Some(value) => db.put_cf(events, &key, value).unwrap(),
    }
    if markers {
        forget_that_scopes_are_marked(&db, tenant);
        let start = [&[16], tenant.as_bytes().as_slice()].concat();
        db.delete_range_cf(events, &start, &[&start[..], &[255]].concat()).unwrap();
    }
}

#[test]
fn damage_to_one_event_changes_what_is_known_about_no_scope() {
    // The location of the second or the last event, in a store with or without markers.
    for (which, value, old) in [
        (1, Some(&b"x"[..]), true),
        (1, None, true),
        (2, Some(b"x"), true),
        (2, None, true),
        (2, Some(b"x"), false),
        (2, None, false),
    ] {
        let dir = tempdir().unwrap();
        let store = open(dir.path());
        let tenant = tenant_with_access(&store, "token");
        for name in ["b", "c"] {
            let grant = grant("agent:one", &format!("org:demo/ws:{name}"), Action::Capture);
            store.put_grant(tenant, &grant).unwrap();
        }
        for name in ["a", "c", "b"] {
            say(&store, name);
        }
        let change = store.changes_after(tenant, which, 1).unwrap()[0].change;
        let Change::Insert { event_id } = change else { panic!("not an insert") };
        drop(store);
        damage(dir.path(), tenant, event_id, value, old);
        let store = open(dir.path());
        assert_eq!(changed(&store, tenant), [1, 3, 2], "{which} {value:?} {old}");
        say(&store, "b");
        drop(store);
        assert_eq!(changed(&open(dir.path()), tenant), [1, 4, 2], "{which} {value:?} {old}");
    }
}

/// Two events, of which damage hides the second from the locations or the markers.
fn store_that_lost_an_event(lost: u8) {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let tenant = tenant_with_access(&store, "token");
    for key in 0..2 {
        store.capture(&login(&store, "token"), &numbered(key), || NOW).unwrap();
    }
    drop(store);
    let db = database(dir.path());
    let events = db.cf_handle("events").unwrap();
    forget_that_scopes_are_marked(&db, tenant);
    let markers = [&[16], tenant.as_bytes().as_slice()].concat();
    if lost == 16 {
        db.delete_range_cf(events, &markers, &[&markers[..], &[255]].concat()).unwrap();
    }
    // The second event itself, and maybe all locations.
    for (kind, only) in [(6, None), (5, Some(2_u64.to_be_bytes()))] {
        if kind == 6 && lost != 6 {
            continue;
        }
        let start = [&[kind], tenant.as_bytes().as_slice()].concat();
        let keys = db.prefix_iterator_cf(events, &start).map(|entry| entry.unwrap().0);
        let keys: Vec<_> = keys.take_while(|key| key.starts_with(&start)).collect();
        assert_eq!(keys.len(), 2);
        for key in keys.iter().filter(|key| only.is_none_or(|end| key.ends_with(&end))) {
            db.delete_cf(events, key).unwrap();
        }
    }
    drop(db);
    let store = open(dir.path());
    assert!(store.scope_changed_after(tenant, &request("a").scope, 1).unwrap());
    assert!(!store.scope_changed_after(tenant, &request("a").scope, 2).unwrap());
}

#[test]
fn a_change_is_remembered_if_a_marker_or_a_location_still_tells_of_it() {
    store_that_lost_an_event(6);
    store_that_lost_an_event(16);
}

#[test]
fn newest_changes_are_searched_for_once_even_beside_a_tenant_that_is_damaged() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let tenants = ["one", "two"].map(|token| {
        let tenant = tenant_with_access(&store, token);
        store.capture(&login(&store, token), &numbered(0), || NOW).unwrap();
        tenant
    });
    drop(store);
    let remove_markers = |db: &rocksdb::DB, tenant: Uuid| {
        let (events, start) = (db.cf_handle("events").unwrap(), [&[16], &tenant.as_bytes()[..]]);
        let start = start.concat();
        db.delete_range_cf(events, &start, &[&start[..], &[255]].concat()).unwrap();
    };
    let db = database(dir.path());
    forget_that_scopes_are_marked(&db, tenants[0]);
    forget_that_scopes_are_marked(&db, tenants[1]);
    let bad = [&[5], tenants[0].as_bytes().as_slice(), &[0, 0, 0, 1, b'?'], &[0; 8]].concat();
    db.put_cf(db.cf_handle("events").unwrap(), bad, b"x").unwrap();
    remove_markers(&db, tenants[1]);
    drop(db);
    let scope = request("a").scope;
    let changed = |position| {
        let store = open(dir.path());
        tenants.map(|tenant| store.scope_changed_after(tenant, &scope, position).unwrap())
    };
    assert_eq!((changed(0), changed(1)), ([true, true], [true, false]));
    // It would come back if the second tenant were searched again.
    remove_markers(&database(dir.path()), tenants[1]);
    assert_eq!(changed(0), [true, false]);
}

#[test]
fn a_tenant_whose_newest_changes_cannot_be_found_stays_behind_after_later_writes() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let tenant = tenant_with_access(&store, "token");
    store.put_grant(tenant, &grant("agent:one", SCOPE, Action::Decide)).unwrap();
    for key in 0..2 {
        store.capture(&login(&store, "token"), &numbered(key), || NOW).unwrap();
    }
    drop(store);
    let db = database(dir.path());
    forget_that_scopes_are_marked(&db, tenant);
    let events = db.cf_handle("events").unwrap();
    let markers = [&[16], tenant.as_bytes().as_slice()].concat();
    db.delete_range_cf(events, &markers, &[&markers[..], &[255]].concat()).unwrap();
    // The key of an event of a scope with an impossible name.
    let key = [&[5], tenant.as_bytes().as_slice(), &[0, 0, 0, 1, b'?'], &[0; 8]].concat();
    db.put_cf(events, &key, b"x").unwrap();
    drop(db);
    let behind = |store: &Store| store.scope_changed_after(tenant, &request("a").scope, 9).unwrap();
    let store = open(dir.path());
    assert!(behind(&store));
    // The tenant's last change is now one that needs no marker.
    send(&store, &login(&store, "token"), &record(json!(1), ALWAYS), 1_000);
    drop(store);
    assert!(behind(&open(dir.path())));
    // Once the damage is gone, it is found.
    let db = database(dir.path());
    db.delete_cf(db.cf_handle("events").unwrap(), &key).unwrap();
    drop(db);
    let store = open(dir.path());
    assert!(!behind(&store));
    assert!(store.scope_changed_after(tenant, &request("a").scope, 1).unwrap());
}

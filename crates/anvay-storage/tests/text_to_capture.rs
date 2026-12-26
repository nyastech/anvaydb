//! V08b: who may have the text of an event suggested as a review.
#![allow(clippy::unwrap_used)]

mod support;

use anvay_core::{Action, Grant};
use anvay_storage::StoreError;
use support::{NOW, SCOPE, grant, login, open, request, tenant_with_access};

#[test]
fn v08b_05_a_text_to_capture_needs_both_permissions_at_the_same_moment() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let tenant = tenant_with_access(&store, "token");
    let caller = login(&store, "token");
    let id = store.capture(&caller, &request("text"), || NOW).unwrap().event_id;
    let set = |action, revoked| {
        store.put_grant(tenant, &Grant { revoked, ..grant("agent:one", SCOPE, action) }).unwrap();
    };
    assert!(store.event_text_to_capture(&caller, id, || NOW).unwrap().is_some());
    set(Action::Capture, true);
    let changed = store.event_text_to_capture(&caller, id, || {
        // The caller never has both.
        set(Action::Lookup, true);
        set(Action::Capture, false);
        NOW
    });
    assert!(matches!(changed, Err(StoreError::Denied)));
    assert!(store.event_text_to_capture(&caller, id, || NOW).unwrap().is_none());
}

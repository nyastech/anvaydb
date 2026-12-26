//! Events that are erased.
#![allow(dead_code)] // Each test file uses its own part of these helpers.

use anvay_core::{Action, CaptureRequest};
use anvay_storage::{Erased, FactRequest, Identity, Store};
use uuid::Uuid;

use super::facts::{decider, scope};
use super::{NOW, SCOPE, grant, request};

pub fn eraser(store: &Store, token: &str) -> Identity {
    let caller = decider(store, token);
    for action in [Action::Erase, Action::Operate] {
        store.put_grant(caller.tenant(), &grant("agent:one", SCOPE, action)).unwrap();
    }
    caller
}

pub fn capture(store: &Store, caller: &Identity, key: &str) -> Uuid {
    let request = CaptureRequest { idempotency_key: Some(key.into()), ..request(key) };
    store.capture(caller, &request, || NOW).unwrap().event_id
}

pub fn erase(store: &Store, caller: &Identity, ids: &[Uuid]) -> Erased {
    store.erase_events(caller, &scope(SCOPE), ids, || NOW).unwrap()
}

/// Everything except rewriting files.
pub fn purge(store: &Store) {
    for unfinished in store.unfinished_erasures().unwrap() {
        while store.purge_step(unfinished.tenant, unfinished.id).unwrap() {}
    }
}

pub fn from(source: Uuid, fact: FactRequest) -> FactRequest {
    FactRequest { sources: vec![source], reason: Some("r7Gy5Nd2".into()), ..fact }
}

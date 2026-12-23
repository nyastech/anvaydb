#![allow(clippy::unwrap_used)] // Helpers outside #[test] functions.

use anvay_core::{Action, Denied, Grant, Principal, ScopePath, Timestamp, authorize};

const EXPIRY: Timestamp = Timestamp::from_micros(1_000);
const BEFORE: Timestamp = Timestamp::from_micros(999);

fn grant() -> Grant {
    Grant {
        principal: Principal::parse("agent:one").unwrap(),
        scope: ScopePath::parse("org:demo/ws:a").unwrap(),
        action: Action::Capture,
        expires_at: Some(EXPIRY),
        revoked: false,
    }
}

fn check(grant: &Grant, actor: &str, scope: &str, action: Action, now: Timestamp) -> bool {
    let actor = Principal::parse(actor).unwrap();
    let scope = ScopePath::parse(scope).unwrap();
    authorize([grant], &actor, &scope, action, now).is_ok()
}

#[test]
fn v02a_02_neither_prefixes_nor_descendants_are_granted() {
    let grant = grant();
    assert!(check(&grant, "agent:one", "org:demo/ws:a", Action::Capture, BEFORE));
    for scope in ["org:demo/ws:ab", "org:demo/ws:a/agent:x", "org:demo", "org:demo/ws:A"] {
        assert!(!check(&grant, "agent:one", scope, Action::Capture, BEFORE), "{scope}");
    }
}

#[test]
fn v02a_05_06_07_revoked_expired_or_wrong_action_is_denied() {
    let mut grant = grant();
    let scope = "org:demo/ws:a";
    assert!(!check(&grant, "agent:one", scope, Action::Capture, EXPIRY));
    assert!(!check(&grant, "agent:one", scope, Action::Lookup, BEFORE));
    assert!(!check(&grant, "agent:two", scope, Action::Capture, BEFORE));
    grant.revoked = true;
    assert!(!check(&grant, "agent:one", scope, Action::Capture, BEFORE));
}

#[test]
fn no_grants_means_no_access() {
    let grant = grant();
    let result = authorize([], &grant.principal, &grant.scope, Action::Capture, BEFORE);
    assert_eq!(result, Err(Denied));
}

use std::path::Path;

use anvay_core::{
    Action, CaptureRequest, Content, Grant, Modality, Principal, ScopePath, Timestamp,
};
use anvay_storage::{Identity, Options, Store};
use uuid::Uuid;

pub const NOW: Timestamp = Timestamp::from_micros(1_000);
pub const SCOPE: &str = "org:demo/ws:a";

pub fn open(dir: &Path) -> Store {
    Store::open(dir, Options::default()).unwrap()
}

pub fn grant(actor: &str, scope: &str, action: Action) -> Grant {
    Grant {
        principal: Principal::parse(actor).unwrap(),
        scope: ScopePath::parse(scope).unwrap(),
        action,
        expires_at: None,
        revoked: false,
    }
}

pub fn tenant_with_access(store: &Store, token: &str) -> Uuid {
    let tenant = store.create_tenant().unwrap();
    let actor = Principal::parse("agent:one").unwrap();
    store.add_credential(tenant, &actor, token, None).unwrap();
    for action in [Action::Capture, Action::Lookup] {
        store.put_grant(tenant, &grant("agent:one", SCOPE, action)).unwrap();
    }
    tenant
}

pub fn login(store: &Store, token: &str) -> Identity {
    store.authenticate(token, NOW).unwrap()
}

pub fn request(text: &str) -> CaptureRequest {
    CaptureRequest {
        scope: ScopePath::parse(SCOPE).unwrap(),
        modality: Modality::Feedback,
        content: Content::Text { text: text.into() },
        observed_at: NOW,
        labels: vec!["review".into()],
        idempotency_key: Some("key-1".into()),
    }
}

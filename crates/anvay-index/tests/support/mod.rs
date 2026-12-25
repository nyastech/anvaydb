#![allow(dead_code)] // Each test file uses its own part of these helpers.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anvay_core::{
    Action, CaptureRequest, Content, Grant, Modality, Principal, ScopePath, Timestamp,
};
use anvay_index::{Entry, Progress, TextIndex};
use anvay_storage::{Identity, Options, Store};
use tempfile::tempdir;
use uuid::Uuid;

pub const NOW: Timestamp = Timestamp::from_micros(1_000);
pub const SCOPE: &str = "org:demo/ws:a";

pub fn open(dir: &Path) -> Arc<Store> {
    Arc::new(Store::open(dir, Options::default()).unwrap())
}

pub fn tenant(store: &Store, token: &str) -> Identity {
    let actor = Principal::parse("agent:one").unwrap();
    let grant = Grant {
        principal: actor.clone(),
        scope: ScopePath::parse(SCOPE).unwrap(),
        action: Action::Capture,
        expires_at: None,
        revoked: false,
    };
    store.provision(Uuid::now_v7(), &actor, token, &[grant]).unwrap();
    store.authenticate(token, NOW).unwrap()
}

pub fn text(words: &str) -> Content {
    Content::Text { text: words.into() }
}

pub fn capture(store: &Store, caller: &Identity, words: &str) -> Uuid {
    let request = CaptureRequest {
        scope: ScopePath::parse(SCOPE).unwrap(),
        modality: Modality::Feedback,
        content: text(words),
        observed_at: NOW,
        labels: vec![],
        idempotency_key: None,
    };
    store.capture(caller, &request, || NOW).unwrap().event_id
}

pub fn catch_up(index: &TextIndex) {
    while index.step().unwrap() != Progress::Idle {}
}

pub fn find(index: &TextIndex, caller: &Identity, words: &str) -> Vec<Uuid> {
    let scope = ScopePath::parse(SCOPE).unwrap();
    let hits = index.search(caller.tenant(), &scope, words, 1_000).unwrap();
    hits.iter().map(|hit| hit.event_id).collect()
}

/// The entries of an index newly built from the same store.
pub fn rebuilt(store: &Arc<Store>) -> Vec<Entry> {
    let dir = tempdir().unwrap();
    let index = TextIndex::open(Arc::clone(store), dir.path());
    assert_eq!(index.step().unwrap(), Progress::Rebuilt);
    index.entries().unwrap()
}

pub fn assert_matches_rebuild(store: &Arc<Store>, index: &TextIndex) {
    catch_up(index);
    assert_eq!(index.entries().unwrap(), rebuilt(store));
}

pub fn live_folder(dir: &Path) -> std::path::PathBuf {
    let folders: Vec<_> = std::fs::read_dir(dir.join("index/text"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect();
    assert_eq!(folders.len(), 1, "{folders:?}");
    folders[0].clone()
}

/// Ends the helper threads even when a check fails, or the test would hang.
pub struct StopOnDrop<'a>(pub &'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

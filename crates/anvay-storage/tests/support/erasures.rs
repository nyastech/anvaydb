//! Events that are erased.
#![allow(dead_code)] // Each test file uses its own part of these helpers.

use std::io::ErrorKind;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use anvay_core::{Action, CaptureRequest};
use anvay_storage::{Erased, FactRequest, Identity, Store, StoreError};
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

/// Returns whether nothing is left in any file. Like the server, it does all again if a file
/// may not have been rewritten.
pub fn rewrite(store: &Store) -> Result<bool, StoreError> {
    for _ in 0..5 {
        if rewrite_once(store)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn rewrite_once(store: &Store) -> Result<bool, StoreError> {
    let Some(replaced) = store.rewrite_files(&store.unfinished_erasures()?)? else {
        return Ok(false);
    };
    for _ in 0..30 {
        if store.replaced_files_gone(&replaced)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What every file of the database has, or nothing if one vanished meanwhile.
fn contents(dir: &Path) -> Option<Vec<Vec<u8>>> {
    let files = std::fs::read_dir(dir.join("db")).unwrap();
    let read = |path| match std::fs::read(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        bytes => Some(bytes.unwrap()),
    };
    files.map(|file| read(file.unwrap().path())).collect()
}

/// Which of these words any file of the database has. An open store removes files at any
/// time, and what one had may then be in a newer one, so it looks again.
pub fn left_in_files(dir: &Path, words: &[&[u8]]) -> Vec<String> {
    let files = (0..100).find_map(|_| contents(dir)).unwrap();
    let is_left = |word: &&&[u8]| {
        files.iter().any(|file| file.windows(word.len()).any(|part| part == **word))
    };
    words.iter().filter(is_left).map(|word| format!("{word:?}")).collect()
}

pub fn from(source: Uuid, fact: FactRequest) -> FactRequest {
    FactRequest { sources: vec![source], reason: Some("r7Gy5Nd2".into()), ..fact }
}

/// Ends the threads that look at it, also when an assertion fails.
pub struct StopOnDrop<'a>(pub &'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

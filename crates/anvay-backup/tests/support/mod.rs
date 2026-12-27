//! A store with three places outside it.
#![allow(dead_code)] // Each test file uses its own part of these helpers.
#![allow(clippy::panic)]

pub mod bucket;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anvay_backup::{
    BackupError, Kept, Keys, Places, Publisher, Restored, Urls, Wanted, back_up, restore,
};
use anvay_core::{Action, Grant};
use anvay_storage::{Identity, Options, Store, StoreError};
use tempfile::TempDir;
use uuid::Uuid;

use super::store::erasures::{capture, erase, eraser};
use super::store::{NOW, SCOPE, grant, open};

pub const TOKEN: &str = "token-one";
pub const OTHER: &str = "token-two";
pub const ACTOR: &str = "agent:one";

/// Whether the places of [`Disks`] are buckets. `buckets.rs` runs the same tests once more.
pub const BUCKETS: bool = matches!(env!("CARGO_CRATE_NAME").as_bytes(), b"buckets");

/// The folders of one test, as if on four machines.
pub struct Disks(TempDir, Option<bucket::Running>);

impl Disks {
    pub fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let running = BUCKETS.then(|| bucket::Bucket::new(root.path()).start());
        let disks = Self(root, running);
        for name in ["checkpoints", "ledger", "mark"] {
            fs::create_dir(disks.at(name)).unwrap();
        }
        disks
    }

    pub fn at(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    /// The files of the marks, in order.
    pub fn marks(&self) -> Vec<PathBuf> {
        let mut marks = files(&self.at("mark"));
        marks.retain(|file| file.extension().is_some_and(|end| end == "json"));
        marks
    }

    pub fn url(&self, name: &str) -> (String, Keys) {
        let folder = || (format!("file://{}", self.at(name).display()), Keys::default());
        // Its files are in the same folder.
        self.1.as_ref().map_or_else(folder, |running| {
            (format!("s3://{name}"), bucket::keys(&format!("{name}-key"), &running.address))
        })
    }

    pub fn places(&self) -> Arc<Places> {
        let [backup, ledger, mark] =
            ["checkpoints", "ledger", "mark"].map(|name| Some(self.url(name)));
        let places = Places::new(Urls { backup, ledger, mark }, &self.at("data"));
        Arc::new(places.unwrap().unwrap())
    }
}

/// All files under a folder, in order.
pub fn files(folder: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() { found.extend(files(&path)) } else { found.push(path) }
    }
    found.sort_unstable();
    found
}

/// Copies a folder with all that is in it.
pub fn copy_folder(from: &Path, to: &Path) {
    for file in files(from) {
        let to = to.join(file.strip_prefix(from).unwrap());
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        fs::copy(file, to).unwrap();
    }
}

pub struct Shop {
    pub store: Arc<Store>,
    pub places: Arc<Places>,
    pub publisher: Publisher,
    pub caller: Identity,
}

impl Shop {
    pub fn new(data: &Path, places: Arc<Places>) -> Self {
        let store = open(data);
        let caller = eraser(&store, TOKEN);
        let actor = caller.principal().clone();
        store.add_credential(caller.tenant(), &actor, OTHER, None).unwrap();
        Self::with(store, caller, places)
    }

    /// The store that is in this folder already.
    pub fn reopen(data: &Path, places: Arc<Places>) -> Self {
        let store = open(data);
        let caller = store.authenticate(TOKEN, NOW).unwrap();
        Self::with(store, caller, places)
    }

    fn with(store: Store, caller: Identity, places: Arc<Places>) -> Self {
        let store = Arc::new(store);
        let publisher = Publisher::new(Arc::clone(&store), Arc::clone(&places));
        Self { store, places, publisher, caller }
    }

    pub fn capture(&self, text: &str) -> Uuid {
        capture(&self.store, &self.caller, text)
    }

    pub fn erase(&self, event: Uuid) -> Uuid {
        *erase(&self.store, &self.caller, &[event]).erasures.first().unwrap()
    }

    pub fn put(&self, action: Action, revoked: bool) {
        let grant = Grant { revoked, ..grant(ACTOR, SCOPE, action) };
        self.store.put_grant(self.caller.tenant(), &grant).unwrap();
    }

    pub async fn back_up(&mut self, keep: usize) -> Result<Kept, BackupError> {
        back_up(&self.store, &self.places, keep, NOW, &mut self.publisher).await
    }
}

pub async fn restore_newest(places: &Places, to: &Path) -> Result<Restored, BackupError> {
    restore(places, to, Wanted::default()).await
}

/// Restores, and accepts what the first try names if that is all that keeps it from ending.
pub async fn restore_accepting(places: &Places, to: &Path) -> Result<Restored, BackupError> {
    let code = match restore_newest(places, to).await {
        Err(BackupError::Unmarked { code, .. }) => code,
        Err(other) => return Err(other),
        Ok(done) => panic!("there was nothing to accept: {done:?}"),
    };
    restore(places, to, Wanted { accept_unmarked: Some(code), ..Wanted::default() }).await
}

/// Requires that the restore did not finish, for this reason, and that no server opens it.
pub fn assert_isolated(result: &Result<Restored, BackupError>, to: &Path, why: &str) {
    let error = result.as_ref().unwrap_err().to_string();
    assert!(error.contains(why), "{error}");
    let opened = Store::open(to, Options::default());
    assert!(matches!(opened, Err(StoreError::Isolated)), "{:?}", opened.err());
}

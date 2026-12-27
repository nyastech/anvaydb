//! The ledger and copies of the store. See `verification/V10b/cases.md`.
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

mod support;

use std::fs;
use std::path::Path;

use anvay_core::{Action, Grant, Principal};
use anvay_storage::{Checkpoint, ControlEntry, Identity, Isolation, Options, Store, StoreError};
use support::erasures::{capture, erase, eraser, purge, rewrite};
use support::facts::scope;
use support::{NOW, SCOPE, grant, open};
use uuid::Uuid;

const TOKEN: &str = "token-one";
const OTHER: &str = "token-two";
const ACTOR: &str = "agent:one";

struct Shop {
    store: Store,
    caller: Identity,
}

impl Shop {
    fn new(path: &Path) -> Self {
        let store = open(path);
        let caller = eraser(&store, TOKEN);
        let actor = Principal::parse(ACTOR).unwrap();
        store.add_credential(caller.tenant(), &actor, OTHER, None).unwrap();
        Self { store, caller }
    }

    fn capture(&self, text: &str) -> Uuid {
        capture(&self.store, &self.caller, text)
    }

    fn erase(&self, event: Uuid) -> Uuid {
        *erase(&self.store, &self.caller, &[event]).erasures.first().unwrap()
    }

    fn put(&self, grant: &Grant) {
        self.store.put_grant(self.caller.tenant(), grant).unwrap();
    }
}

fn copy(checkpoint: &Checkpoint, to: &Path) {
    for (name, from) in checkpoint.files().unwrap() {
        fs::copy(from, to.join(name)).unwrap();
    }
}

fn restore(checkpoint: &Checkpoint, to: &Path) -> (Isolation, Store) {
    let mut isolation = Isolation::begin(to, Uuid::nil(), String::new()).unwrap();
    assert!(isolation.needs_files().unwrap());
    copy(checkpoint, to);
    isolation.has_files().unwrap();
    let store = Store::open(to, Options { isolated: true, ..Options::default() }).unwrap();
    (isolation, store)
}

fn found(store: &Store, tenant_identity: &Identity, event: Uuid) -> bool {
    store.event(tenant_identity, event, || NOW).unwrap().is_some()
}

#[test]
fn v10b_01_02_a_copy_gets_the_changes_that_it_lacks() {
    let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let shop = Shop::new(from.path());
    let (kept, erased) = (shop.capture("kept"), shop.capture("private"));
    let checkpoint = shop.store.checkpoint().unwrap();
    let late = shop.capture("after the checkpoint");
    let (erasure, late_erasure) = (shop.erase(erased), shop.erase(late));
    shop.store.revoke_credential(OTHER).unwrap();
    shop.put(&Grant { revoked: true, ..grant(ACTOR, SCOPE, Action::Capture) });
    let head = shop.store.control_head().unwrap();
    let entries = shop.store.control_after(checkpoint.head.sequence, usize::MAX).unwrap();
    assert_eq!(entries.len(), 4);

    let (isolation, store) = restore(&checkpoint, to.path());
    assert_eq!(store.control_head().unwrap(), checkpoint.head);
    let identity = store.authenticate(TOKEN, NOW).unwrap();
    assert!(found(&store, &identity, erased));
    store.apply_control(&entries).unwrap();
    assert_eq!(store.control_head().unwrap(), head);
    assert!(found(&store, &identity, kept));
    assert!(!found(&store, &identity, erased));
    assert!(matches!(store.authenticate(OTHER, NOW), Err(StoreError::Denied)));
    let refused = store.check_access(&identity, &scope(SCOPE), Action::Capture, || NOW);
    assert!(matches!(refused, Err(StoreError::Denied)));
    // Both erasures can be asked about. Only one has something to purge here.
    let events = |id| store.erasure(&identity, id, || NOW).unwrap().unwrap().events();
    assert_eq!((events(erasure), events(late_erasure)), (1, 0));
    assert_eq!(store.unfinished_erasures().unwrap().len(), 1);
    // Applying them again changes nothing.
    assert!(store.apply_control(&entries).is_err());
    assert_eq!(store.control_head().unwrap(), head);

    drop(store);
    let refused = Store::open(to.path(), Options::default());
    assert!(matches!(refused, Err(StoreError::Isolated)));
    let store = Store::open(to.path(), Options { isolated: true, ..Options::default() });
    isolation.end(store.unwrap()).unwrap();
    Store::open(to.path(), Options::default()).unwrap();
}

#[test]
fn v10b_05_an_entry_that_does_not_follow_is_refused() {
    let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let shop = Shop::new(from.path());
    let checkpoint = shop.store.checkpoint().unwrap();
    for action in [Action::Recall, Action::Operate, Action::Assert] {
        shop.put(&grant(ACTOR, SCOPE, action));
    }
    let entries = shop.store.control_after(checkpoint.head.sequence, usize::MAX).unwrap();
    let changed = ControlEntry::parse(&entries[0].json.replace("recall", "decide")).unwrap();
    assert_ne!(changed, entries[0]);
    let (_isolation, store) = restore(&checkpoint, to.path());
    for wrong in [
        vec![entries[1].clone()],
        vec![entries[0].clone(), entries[2].clone()],
        vec![changed, entries[1].clone()],
        vec![entries[0].clone(), entries[0].clone()],
    ] {
        assert!(store.apply_control(&wrong).is_err());
        assert_eq!(store.control_head().unwrap(), checkpoint.head);
    }
    store.apply_control(&entries).unwrap();
    assert_eq!(store.control_head().unwrap(), shop.store.control_head().unwrap());
}

#[test]
fn v10b_14_only_an_empty_folder_is_isolated() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("notes.txt"), "mine").unwrap();
    assert!(Isolation::begin(dir.path(), Uuid::nil(), String::new()).is_err());
    let left: Vec<_> = fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(left, ["notes.txt"]);
    // Files of somebody else that only have a name in common with those of a restore.
    let begin = |path: &Path| Isolation::begin(path, Uuid::nil(), String::new());
    let to = tempfile::tempdir().unwrap();
    let (lock, unfinished) = (to.path().join("LOCK"), to.path().join("ISOLATED.tmp"));
    std::os::unix::fs::symlink(dir.path().join("notes.txt"), &unfinished).unwrap();
    assert!(begin(to.path()).is_err());
    fs::remove_file(&unfinished).unwrap();
    fs::write(&unfinished, "{\"check").unwrap();
    assert!(begin(to.path()).is_err());
    fs::write(&lock, "").unwrap();
    fs::write(&unfinished, "mine").unwrap();
    assert!(begin(to.path()).is_err());
    assert_eq!(fs::read(&unfinished).unwrap(), b"mine");
    // A link is never what a restore left, whatever it leads to.
    let elsewhere = dir.path().join("elsewhere");
    fs::write(&elsewhere, "{\"check").unwrap();
    fs::remove_file(&unfinished).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &unfinished).unwrap();
    assert!(begin(to.path()).is_err());
    fs::remove_file(&unfinished).unwrap();
    // This is what a restore leaves that was interrupted right there.
    fs::write(&unfinished, "{\"check").unwrap();
    begin(to.path()).unwrap();
}

#[test]
fn v11_09_a_restore_that_only_began_leaves_no_folder_for_a_server() {
    let to = tempfile::tempdir().unwrap();
    // With a full disk, the file of the isolation is made, but nothing is in it.
    fs::write(to.path().join("LOCK"), "").unwrap();
    fs::write(to.path().join("ISOLATED.tmp"), "").unwrap();
    let refused = Store::open(to.path(), Options::default()).err();
    assert!(matches!(refused, Some(StoreError::Isolated)));
    assert!(!to.path().join("FORMAT").exists());
    Isolation::begin(to.path(), Uuid::nil(), String::new()).unwrap();
}

#[test]
fn v10b_16_the_ledger_reports_what_is_not_stored_elsewhere() {
    let dir = tempfile::tempdir().unwrap();
    let shop = Shop::new(dir.path());
    let all = shop.store.pending_control().unwrap();
    assert_eq!(all.changes, shop.store.control_sequence().unwrap());
    assert!(all.since.is_some());
    let head = shop.store.control_head().unwrap();
    shop.store.note_stored(head.sequence).unwrap();
    let none = shop.store.pending_control().unwrap();
    assert_eq!((none.changes, none.since), (0, None));
    drop(shop);
    let store = Store::open(dir.path(), Options::default()).unwrap();
    assert_eq!(store.control_head().unwrap(), head);
    assert_eq!(store.control_head_at(head.sequence).unwrap(), Some(head));
    assert_eq!(store.control_head_at(head.sequence + 1).unwrap(), None);
}

#[test]
fn v10b_19_a_checkpoint_leaves_nothing_behind() {
    let dir = tempfile::tempdir().unwrap();
    let shop = Shop::new(dir.path());
    shop.capture("a review");
    let checkpoint = shop.store.checkpoint().unwrap();
    assert!(dir.path().join("checkpoint-staging").exists());
    drop(checkpoint);
    assert!(!dir.path().join("checkpoint-staging").exists());
    drop(shop);
    let staging = dir.path().join("checkpoint-staging");
    fs::create_dir_all(staging.join("db.tmp")).unwrap();
    Store::open(dir.path(), Options::default()).unwrap();
    assert!(!staging.exists());
    // Nor is anything of somebody else removed.
    fs::create_dir(&staging).unwrap();
    fs::write(staging.join("notes"), "mine").unwrap();
    let refused = Store::open(dir.path(), Options::default());
    assert!(matches!(refused, Err(StoreError::Inconsistent(_))));
    assert_eq!(fs::read(staging.join("notes")).unwrap(), b"mine");
}

#[test]
fn v10b_01_no_erasure_completes_while_a_checkpoint_has_its_files() {
    let dir = tempfile::tempdir().unwrap();
    let shop = Shop::new(dir.path());
    let event = shop.capture("private words");
    let checkpoint = shop.store.checkpoint().unwrap();
    shop.erase(event);
    purge(&shop.store);
    assert!(!rewrite(&shop.store).unwrap());
    drop(checkpoint);
    assert!(rewrite(&shop.store).unwrap());
}

#[test]
fn v10b_14_a_second_restore_cannot_touch_the_files_of_the_first() {
    let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let shop = Shop::new(from.path());
    let checkpoint = shop.store.checkpoint().unwrap();
    let begin = || Isolation::begin(to.path(), Uuid::nil(), String::new());
    let first = begin().unwrap();
    assert!(matches!(begin(), Err(StoreError::Locked)));
    drop(first);
    let (isolation, store) = restore(&checkpoint, to.path());
    assert!(matches!(begin(), Err(StoreError::Locked)));
    isolation.end(store).unwrap();
    assert!(matches!(begin(), Err(StoreError::Inconsistent(_))));
    Store::open(to.path(), Options::default()).unwrap();
}

#[test]
fn v10b_19_a_second_checkpoint_waits_for_the_first() {
    let from = tempfile::tempdir().unwrap();
    let shop = Shop::new(from.path());
    let first = shop.store.checkpoint().unwrap();
    assert!(matches!(shop.store.checkpoint(), Err(StoreError::Staged)));
    assert!(first.files().unwrap().iter().all(|(_, file)| file.exists()));
    drop(first);
    drop(shop.store.checkpoint().unwrap());
}

#[test]
fn v10b_19_a_checkpoint_keeps_its_folder_from_the_next_store() {
    let from = tempfile::tempdir().unwrap();
    let shop = Shop::new(from.path());
    let checkpoint = shop.store.checkpoint().unwrap();
    drop(shop);
    assert!(matches!(Store::open(from.path(), Options::default()), Err(StoreError::Locked)));
    drop(checkpoint);
    Store::open(from.path(), Options::default()).unwrap();
}

#[test]
fn v10b_16_all_changes_of_one_write_stay_together_in_the_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let shop = Shop::new(dir.path());
    let before = shop.store.control_sequence().unwrap();
    let grants = [Action::Recall, Action::Promote, Action::Operate]
        .map(|action| grant(ACTOR, "org:demo/ws:b", action));
    let actor = Principal::parse(ACTOR).unwrap();
    // It takes away both tokens, and adds the grants and one token.
    shop.store.provision(shop.caller.tenant(), &actor, "token-three", &grants).unwrap();
    shop.put(&grants[0]);
    let end = shop.store.control_sequence().unwrap();
    // As with a limit that is reached in the middle.
    let of_one_write = shop.store.control_after(before, 1).unwrap();
    assert_eq!(of_one_write.len() as u64, end - 1 - before);
    assert!(of_one_write.len() > 4);
    assert_eq!(shop.store.control_after(end - 1, 1).unwrap().len(), 1);
}

#[test]
fn v10b_11_a_store_has_one_writer_however_many_ask_first() {
    for _ in 0..20 {
        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path());
        let start = std::sync::Barrier::new(4);
        let ask = || {
            start.wait();
            store.control_writer().unwrap()
        };
        // An array, since all have to be started before one is waited for.
        let writers = std::thread::scope(|scope| {
            [(); 4].map(|()| scope.spawn(ask)).map(|asked| asked.join().unwrap())
        });
        assert!(writers.iter().all(|writer| *writer == writers[0]), "{writers:?}");
    }
}

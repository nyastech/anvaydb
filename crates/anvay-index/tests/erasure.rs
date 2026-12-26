//! Erased events in the text index and its files.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]
// Each test tells one story from start to end.
#![allow(clippy::too_many_lines)]

mod support;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anvay_core::{Action, Grant, Principal, ScopePath};
use anvay_index::{Progress, TextIndex};
use anvay_storage::{Identity, Store};
use support::*;
use tempfile::tempdir;
use uuid::Uuid;

fn eraser(store: &Store) -> Identity {
    let caller = tenant(store, "token");
    let grant = Grant {
        principal: Principal::parse("agent:one").unwrap(),
        scope: ScopePath::parse(SCOPE).unwrap(),
        action: Action::Erase,
        expires_at: None,
        revoked: false,
    };
    store.put_grant(caller.tenant(), &grant).unwrap();
    caller
}

fn erase(store: &Store, caller: &Identity, ids: &[Uuid]) {
    let scope = ScopePath::parse(SCOPE).unwrap();
    store.erase_events(caller, &scope, ids, || NOW).unwrap();
}

fn purge(store: &Store) {
    for unfinished in store.unfinished_erasures().unwrap() {
        while store.purge_step(unfinished.tenant, unfinished.id).unwrap() {}
    }
}

/// The files of segments, by which a rewritten one can be told.
fn segments(dir: &Path) -> Vec<String> {
    let names = std::fs::read_dir(live_folder(dir)).unwrap().map(|entry| entry.unwrap());
    let names = names.map(|entry| entry.file_name().into_string().unwrap());
    let kind = |name: &String| Path::new(name).extension().map(ToOwned::to_owned);
    names.filter(|name| kind(name).is_some_and(|k| k == "store" || k == "term")).collect()
}

#[test]
fn v10a_12_files_with_erased_text_are_replaced_and_others_stay() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = eraser(&store);
    let ids: Vec<_> = (0..20).map(|n| capture(&store, &caller, &format!("door {n}"))).collect();
    let index = TextIndex::open(Arc::clone(&store), dir.path());
    catch_up(&index);
    let old = segments(dir.path());
    assert!(index.rewrite().unwrap(), "nothing is to be done");
    assert_eq!(segments(dir.path()), old);
    erase(&store, &caller, &ids[..5]);
    purge(&store);
    catch_up(&index);
    assert_eq!(find(&index, &caller, "door").len(), 15);
    assert!(index.rewrite().unwrap());
    let new = segments(dir.path());
    assert!(!old.is_empty() && !new.is_empty());
    assert!(!old.iter().any(|name| new.contains(name)), "{old:?} {new:?}");
    // All that is left goes, too.
    erase(&store, &caller, &ids);
    purge(&store);
    catch_up(&index);
    assert!(index.rewrite().unwrap());
    assert!(!new.iter().any(|name| segments(dir.path()).contains(name)));
    let later = capture(&store, &caller, "door later");
    catch_up(&index);
    drop(index);
    let index = TextIndex::open(Arc::clone(&store), dir.path());
    assert_ne!(index.step().unwrap(), Progress::Rebuilt);
    assert_eq!(find(&index, &caller, "door"), [later]);
    assert_matches_rebuild(&store, &index);
}

#[test]
fn v10a_10_an_erasure_during_a_rebuild_or_before_a_commit_is_not_lost() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = eraser(&store);
    let ids: Vec<_> = (0..400).map(|_| capture(&store, &caller, "door")).collect();
    let live = TextIndex::open(Arc::clone(&store), dir.path());
    catch_up(&live);
    let stop = AtomicBool::new(false);
    let made = std::thread::scope(|threads| {
        let stopping = StopOnDrop(&stop);
        let erasing = threads.spawn(|| {
            let mut erased = 0;
            for id in &ids[..350] {
                erase(&store, &caller, &[*id]);
                erased += 1;
                if erased % 3 == 0 {
                    purge(&store);
                }
                if stop.load(Ordering::Relaxed) && erased > 50 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            erased
        });
        let made: Vec<_> = (0..6)
            .map(|_| {
                let fresh = tempdir().unwrap();
                let index = TextIndex::open(Arc::clone(&store), fresh.path());
                assert_eq!(index.step().unwrap(), Progress::Rebuilt);
                (fresh, index)
            })
            .collect();
        drop(stopping);
        (made, erasing.join().unwrap())
    });
    let (made, erased) = made;
    purge(&store);
    let expected = rebuilt(&store);
    assert_eq!(expected.len(), 400 - erased);
    for (_folder, index) in made {
        catch_up(&index);
        assert_eq!(index.entries().unwrap(), expected);
        assert!(index.rewrite().unwrap());
        assert_eq!(index.entries().unwrap(), expected);
    }
    // This one has not seen any of it, as after a crash before its commit.
    drop(live);
    let live = TextIndex::open(Arc::clone(&store), dir.path());
    assert_ne!(live.step().unwrap(), Progress::Rebuilt);
    assert_matches_rebuild(&store, &live);
}

#[test]
fn v10a_13_the_index_follows_while_its_files_are_rewritten() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = eraser(&store);
    let index = TextIndex::open(Arc::clone(&store), dir.path());
    catch_up(&index);
    let stop = AtomicBool::new(false);
    std::thread::scope(|threads| {
        let _stopping = StopOnDrop(&stop);
        threads.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                capture(&store, &caller, "door");
                index.step().unwrap();
            }
        });
        for _ in 0..15 {
            let id = capture(&store, &caller, "gone");
            let end = Instant::now() + Duration::from_secs(10);
            while !find(&index, &caller, "gone").contains(&id) {
                assert!(Instant::now() < end);
                std::thread::sleep(Duration::from_millis(1));
            }
            erase(&store, &caller, &[id]);
            purge(&store);
            // A merge of the index's own can be in the way for a moment.
            while !find(&index, &caller, "gone").is_empty() || !index.rewrite().unwrap() {
                assert!(Instant::now() < end);
            }
        }
    });
    assert_matches_rebuild(&store, &index);
    assert!(find(&index, &caller, "door").len() > 15);
}

#[test]
fn v10a_12_an_earlier_index_that_cannot_be_removed_keeps_its_text_from_counting_as_gone() {
    use std::fs::{Permissions, set_permissions};
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = eraser(&store);
    let [id, _] = ["door", "door too"].map(|words| capture(&store, &caller, words));
    let index = TextIndex::open(Arc::clone(&store), dir.path());
    catch_up(&index);
    // What a rebuild leaves behind if it cannot remove the index from before.
    let (live, files) = (live_folder(dir.path()), segments(dir.path()));
    let old = live.with_file_name(Uuid::now_v7().simple().to_string());
    let locked = old.join("locked");
    std::fs::create_dir_all(&locked).unwrap();
    for name in files.iter().map(String::as_str).chain(["OWNER"]) {
        std::fs::copy(live.join(name), old.join(name)).unwrap();
    }
    std::fs::write(locked.join("text"), "door").unwrap();
    set_permissions(&locked, Permissions::from_mode(0o500)).unwrap();
    erase(&store, &caller, &[id]);
    purge(&store);
    catch_up(&index);
    let done = index.rewrite();
    let owned = old.join("OWNER").exists();
    set_permissions(&locked, Permissions::from_mode(0o700)).unwrap();
    assert!(!matches!(done, Ok(true)), "it counts as gone");
    assert!(owned, "nobody could tell any more whose it is");
    // The present index loses the text all the same.
    assert!(!files.iter().any(|name| live.join(name).exists()));
    assert!(index.rewrite().unwrap());
    assert!(!old.exists());
}

#[test]
fn v10a_12_an_index_without_a_readable_owner_keeps_its_text_from_counting_as_gone() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = eraser(&store);
    capture(&store, &caller, "door");
    let index = TextIndex::open(Arc::clone(&store), dir.path());
    catch_up(&index);
    let live = live_folder(dir.path());
    let add = || live.with_file_name(Uuid::now_v7().simple().to_string());
    // Making a folder can be cut short, which leaves nothing in it.
    let empty = add();
    std::fs::create_dir(&empty).unwrap();
    assert!(index.rewrite().unwrap());
    assert!(!empty.exists());
    let (missing, damaged) = (add(), add());
    for folder in [&missing, &damaged] {
        std::fs::create_dir(folder).unwrap();
        std::fs::write(folder.join("text"), "door").unwrap();
    }
    std::fs::write(damaged.join("OWNER"), "{").unwrap();
    for folder in [&missing, &damaged] {
        let error = index.rewrite().unwrap_err();
        assert!(matches!(&error, anvay_index::IndexError::Folder(_)), "{error}");
        assert!(folder.join("text").exists(), "it may be of another store");
        std::fs::remove_dir_all(folder).unwrap();
    }
    assert!(index.rewrite().unwrap());
}

#[test]
fn v10a_12_a_link_among_the_indexes_is_not_followed() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = eraser(&store);
    let id = capture(&store, &caller, "door");
    let index = TextIndex::open(Arc::clone(&store), dir.path());
    catch_up(&index);
    let live = live_folder(dir.path());
    let link = live.with_file_name(Uuid::now_v7().simple().to_string());
    std::os::unix::fs::symlink(&live, &link).unwrap();
    let files = || std::fs::read_dir(&live).unwrap().count();
    let before = files();
    index.rewrite().unwrap_err();
    assert_eq!(files(), before);
    std::fs::remove_file(&link).unwrap();
    assert!(index.rewrite().unwrap());
    assert_eq!(find(&index, &caller, "door"), [id]);
}

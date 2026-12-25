//! Lost, damaged and foreign files, and what they lead to.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod support;

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use anvay_core::ScopePath;
use anvay_index::{Progress, TextIndex, Unavailable};
use support::*;
use tempfile::tempdir;
use uuid::Uuid;

fn damage_file(dir: &Path, ending: &str) {
    let mut files = std::fs::read_dir(live_folder(dir)).unwrap().map(|entry| entry.unwrap().path());
    let file = files.find(|path| path.to_str().unwrap().ends_with(ending)).expect(ending);
    let mut bytes = std::fs::read(&file).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 1;
    std::fs::write(file, bytes).unwrap();
}

/// Changes the file that names the live generation.
fn rewrite_live(dir: &Path, from: &str, to: &str) {
    let live = dir.join("index/text/LIVE");
    let text = std::fs::read_to_string(&live).unwrap();
    assert!(text.contains(from), "{text}");
    std::fs::write(&live, text.replace(from, to)).unwrap();
}

fn damage(dir: &Path, what: &str, store: Uuid) {
    let live = dir.join("index/text/LIVE");
    match what {
        "no index" => std::fs::remove_dir_all(dir.join("index")).unwrap(),
        "no live name" => std::fs::remove_file(live).unwrap(),
        "a damaged live name" => std::fs::write(live, "{").unwrap(),
        "no generation" => std::fs::remove_dir_all(live_folder(dir)).unwrap(),
        "another format" => rewrite_live(dir, "\"format\":1", "\"format\":2"),
        "another analyzer" => rewrite_live(dir, "\"analyzer\":1", "\"analyzer\":2"),
        "another store" => rewrite_live(dir, &store.to_string(), &Uuid::nil().to_string()),
        ending => damage_file(dir, ending),
    }
}

#[test]
fn v05a_04_05_missing_damaged_and_foreign_indexes_are_rebuilt_and_never_answer() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = tenant(&store, "token");
    for n in 0..50 {
        capture(&store, &caller, &format!("alpha w{n}"));
    }
    catch_up(&TextIndex::open(Arc::clone(&store), dir.path()));
    let expected = rebuilt(&store);
    let lost = ["no index", "no live name", "a damaged live name", "no generation"];
    let foreign = ["another format", "another analyzer", "another store"];
    let files = ["meta.json", ".term", ".idx", ".fast", ".fieldnorm"];
    for what in lost.into_iter().chain(foreign).chain(files) {
        damage(dir.path(), what, store.store_id());
        let index = TextIndex::open(Arc::clone(&store), dir.path());
        let scope = ScopePath::parse(SCOPE).unwrap();
        let found = index.search(caller.tenant(), &scope, "alpha", 10);
        assert_eq!(found, Err(Unavailable), "{what}");
        assert_eq!(index.position(caller.tenant()), None, "{what}");
        // The store does not depend on its index.
        let extra = capture(&store, &caller, "while there is no index");
        store.remove_event(caller.tenant(), extra).unwrap();
        assert_eq!(index.step().unwrap(), Progress::Rebuilt, "{what}");
        assert_eq!(index.entries().unwrap(), expected, "{what}");
        live_folder(dir.path());
    }
}

#[test]
fn an_index_ahead_of_its_store_is_rebuilt() {
    // As after the store alone was put back to an earlier state.
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = tenant(&store, "token");
    capture(&store, &caller, "alpha");
    let copy = tempdir().unwrap();
    drop(store);
    let status = Command::new("cp").arg("-r").arg(dir.path().join(".")).arg(copy.path()).status();
    assert!(status.unwrap().success());
    let store = open(dir.path());
    capture(&store, &caller, "beta");
    catch_up(&TextIndex::open(Arc::clone(&store), dir.path()));
    drop(store);
    std::fs::rename(dir.path().join("index"), copy.path().join("index")).unwrap();
    let store = open(copy.path());
    let index = TextIndex::open(Arc::clone(&store), copy.path());
    assert_eq!(index.position(caller.tenant()), None);
    assert_matches_rebuild(&store, &index);
    assert_eq!(find(&index, &caller, "beta"), Vec::<Uuid>::new());
}

#[test]
fn v05a_08_unfinished_remains_are_not_used_and_only_our_own_are_removed() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = tenant(&store, "token");
    capture(&store, &caller, "alpha");
    catch_up(&TextIndex::open(Arc::clone(&store), dir.path()));
    let root = dir.path().join("index/text");
    let live = live_folder(dir.path());
    let owner = std::fs::read_to_string(live.join("OWNER")).unwrap();
    let add = |name: &str, owner: Option<&str>| {
        std::fs::create_dir(root.join(name)).unwrap();
        std::fs::write(root.join(name).join("meta.json"), "partial").unwrap();
        if let Some(owner) = owner {
            std::fs::write(root.join(name).join("OWNER"), owner).unwrap();
        }
    };
    add("ours", Some(&owner));
    let id = store.store_id().to_string();
    add("theirs", Some(&owner.replace(&id, &Uuid::nil().to_string())));
    add("unknown", None);
    let index = TextIndex::open(Arc::clone(&store), dir.path());
    assert_eq!(find(&index, &caller, "alpha").len(), 1);
    let exists = |name: &str| root.join(name).exists();
    assert!(live.exists() && !exists("ours") && exists("theirs") && exists("unknown"));
}

/// Overwrites or deletes stored records whose key ends like this.
fn damage_store(dir: &Path, family: &str, key_end: &[u8], value: Option<&[u8]>) {
    let options = rocksdb::Options::default();
    let path = dir.join("db");
    let names = rocksdb::DB::list_cf(&options, &path).unwrap();
    let db = rocksdb::DB::open_cf(&options, &path, names).unwrap();
    let family = db.cf_handle(family).unwrap();
    let keys: Vec<_> = db
        .iterator_cf(family, rocksdb::IteratorMode::Start)
        .map(|entry| entry.unwrap().0)
        .filter(|key| key.ends_with(key_end))
        .collect();
    assert_eq!(keys.len(), 1);
    match value {
        Some(value) => db.put_cf(family, &keys[0], value).unwrap(),
        None => db.delete_cf(family, &keys[0]).unwrap(),
    }
}

#[test]
fn a_damaged_change_log_is_noticed_and_leads_to_a_rebuild() {
    for value in [Some(&b"junk"[..]), None] {
        let dir = tempdir().unwrap();
        let store = open(dir.path());
        let caller = tenant(&store, "token");
        capture(&store, &caller, "alpha one");
        catch_up(&TextIndex::open(Arc::clone(&store), dir.path()));
        // The newest change, so no later one shows the gap.
        capture(&store, &caller, "alpha two");
        drop(store);
        // Another number follows the sequence in the key.
        let key_end = [2_u64.to_be_bytes(), 0_u64.to_be_bytes()].concat();
        damage_store(dir.path(), "changes", &key_end, value);
        let store = open(dir.path());
        let index = TextIndex::open(Arc::clone(&store), dir.path());
        let scope = ScopePath::parse(SCOPE).unwrap();
        assert!(store.scope_changed_after(caller.tenant(), &scope, 1, 10).unwrap());
        index.step().unwrap_err();
        assert_eq!(find(&index, &caller, "alpha").len(), 1);
        assert_eq!(index.step().unwrap(), Progress::Rebuilt);
        assert_eq!(find(&index, &caller, "alpha").len(), 2);
        capture(&store, &caller, "alpha three");
        catch_up(&index);
        assert_eq!(find(&index, &caller, "alpha").len(), 3);
    }
}

#[test]
fn a_damaged_event_is_left_out_and_does_not_hold_up_the_others() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = tenant(&store, "token");
    let ids = ["alpha one", "alpha two", "alpha three"].map(|text| capture(&store, &caller, text));
    drop(store);
    damage_store(dir.path(), "events", ids[1].as_bytes(), Some(b"junk"));
    let store = open(dir.path());
    let index = TextIndex::open(Arc::clone(&store), dir.path());
    assert_eq!(index.step().unwrap(), Progress::Rebuilt);
    let mut found = find(&index, &caller, "alpha");
    found.sort_unstable();
    assert_eq!(found, [ids[0], ids[2]]);
}

#[test]
fn a_stopped_rebuild_leaves_nothing_behind_and_old_attempts_are_removed() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = tenant(&store, "token");
    capture(&store, &caller, "alpha");
    let index = TextIndex::open(Arc::clone(&store), dir.path());
    index.stop();
    index.step().unwrap_err();
    let root = dir.path().join("index/text");
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
    // A killed attempt cannot clean up. The next one does, even if it fails too.
    let index = TextIndex::open(Arc::clone(&store), dir.path());
    catch_up(&index);
    drop(index);
    std::fs::remove_file(root.join("LIVE")).unwrap();
    let index = TextIndex::open(Arc::clone(&store), dir.path());
    index.stop();
    index.step().unwrap_err();
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
}

#[test]
fn only_the_owner_can_look_into_the_index() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempdir().unwrap();
    // As when an operator made the folder.
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let store = open(dir.path());
    catch_up(&TextIndex::open(Arc::clone(&store), dir.path()));
    let mode = std::fs::metadata(dir.path().join("index")).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
}

#[test]
fn a_damaged_list_of_events_is_replaced_by_replaying_the_changes() {
    const EVENTS: usize = 1_500;
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = tenant(&store, "token");
    for n in 0..EVENTS {
        capture(&store, &caller, &format!("alpha {n}"));
    }
    drop(store);
    let path = dir.path().join("db");
    let files = {
        let options = rocksdb::Options::default();
        let names = rocksdb::DB::list_cf(&options, &path).unwrap();
        let db = rocksdb::DB::open_cf(&options, &path, names).unwrap();
        db.flush_cf(db.cf_handle("events").unwrap()).unwrap();
        db.live_files().unwrap()
    };
    let file = files.iter().filter(|file| file.column_family_name == "events");
    let file = file.max_by_key(|file| file.size).unwrap();
    let file = path.join(file.name.trim_start_matches('/'));
    let intact = std::fs::read(&file).unwrap();
    // Blocks follow each other in the order of their keys. Only damage that hits
    // the list, and not just events, makes reading the list fail.
    let hit = (1..40).any(|part| {
        let mut bytes = intact.clone();
        bytes[intact.len() * part / 40] ^= 1;
        std::fs::write(&file, bytes).unwrap();
        let store = open(dir.path());
        let listed = store.event_ids_after(caller.tenant(), None, EVENTS);
        listed.is_err_and(|error| error.is_damage())
    });
    assert!(hit, "no block of the list was damaged");
    let store = open(dir.path());
    let index = TextIndex::open(Arc::clone(&store), dir.path());
    assert_eq!(index.step().unwrap(), Progress::Rebuilt);
    let found = index.entries().unwrap().len();
    assert!((EVENTS / 2..EVENTS).contains(&found), "{found}");
}

#[test]
fn a_damaged_index_file_is_noticed_when_a_change_cannot_be_applied() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = tenant(&store, "token");
    capture(&store, &caller, "alpha");
    let index = TextIndex::open(Arc::clone(&store), dir.path());
    catch_up(&index);
    // Failing to write alone is no reason to rebuild, but damage is.
    damage_file(dir.path(), ".term");
    let folder = live_folder(dir.path());
    let mode = |mode| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    mode(0o500);
    capture(&store, &caller, "alpha");
    index.step().unwrap_err();
    mode(0o700);
    assert_eq!(index.step().unwrap(), Progress::Rebuilt);
    assert_eq!(find(&index, &caller, "alpha").len(), 2);
}

//! Exports and imports that go wrong. See `verification/V12a/cases.md`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

#[path = "../../anvay-storage/tests/support/mod.rs"]
mod store;
mod support;

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{fs, io};

use anvay_core::CaptureRequest;
use anvay_export::{ExportError, Exported, Manifest, Wanted, export, import};
use anvay_storage::{FaultPoint, Importer, Isolation, Options, Store, StoreError};
use serde_json::{Value, json};
use store::erasures::{erase, purge};
use store::reviews::{agent, rejection, send_review};
use store::{NOW, database, open, request};
use support::{
    CALLERS, Folders, SUBJECTS, answers, assert_isolated, contents, exported, give_tokens, hex,
    records,
};
use uuid::Uuid;

fn assert_refused(folders: &Folders, what: &str) -> ExportError {
    let before = contents(&folders.at("export"));
    let error = folders.import("new").expect_err(what);
    assert_eq!(contents(&folders.at("export")), before);
    // It is refused before anything is made.
    assert!(!folders.at("new").exists(), "{what}: {error}");
    error
}

#[test]
fn v12a_04_a_changed_export_is_refused() {
    let (folders, _, _) = exported();
    let whole = contents(&folders.at("export"));
    for (name, bytes) in &whole {
        let path = folders.at("export").join(name);
        let lines: Vec<_> = bytes.split_inclusive(|byte| *byte == b'\n').collect();
        let swapped = lines.iter().rev().copied().collect::<Vec<_>>().concat();
        let mut others = vec![
            bytes[..bytes.len() - 1].to_vec(),
            bytes[..bytes.len() / 2].to_vec(),
            Vec::new(),
            [bytes.as_slice(), lines[0]].concat(),
            [bytes.as_slice(), b"\n"].concat(),
        ];
        if lines.len() > 1 && swapped != *bytes {
            others.push(swapped);
        }
        for at in [0, bytes.len() / 3, bytes.len() / 2, bytes.len() - 1] {
            let mut changed = bytes.clone();
            changed[at] ^= 1;
            others.push(changed);
        }
        for other in others {
            fs::write(&path, other).unwrap();
            assert_refused(&folders, name);
        }
        fs::remove_file(&path).unwrap();
        assert_refused(&folders, name);
        fs::write(&path, bytes).unwrap();
    }
    let more = folders.at("export").join("more.jsonl");
    fs::write(&more, "").unwrap();
    assert!(assert_refused(&folders, "more").to_string().contains("more.jsonl"));
    fs::remove_file(more).unwrap();
    folders.import("new").unwrap();
}

#[test]
fn v12a_04_files_that_never_end_are_refused() {
    let (folders, _, _) = exported();
    for name in ["manifest.json", "manifest.sha256", "events.jsonl"] {
        let path = folders.at("export").join(name);
        let whole = fs::read(&path).unwrap();
        // It would take all memory, or as long as nobody writes to a pipe.
        let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(1 << 40).unwrap();
        drop(file);
        assert!(folders.import("new").is_err());
        fs::remove_file(&path).unwrap();
        assert!(Command::new("mkfifo").arg(&path).status().unwrap().success());
        assert!(folders.import("new").is_err());
        fs::remove_file(&path).unwrap();
        fs::write(folders.at("elsewhere"), &whole).unwrap();
        std::os::unix::fs::symlink(folders.at("elsewhere"), &path).unwrap();
        assert!(folders.import("new").is_err());
        fs::remove_file(&path).unwrap();
        fs::write(&path, whole).unwrap();
        assert!(!folders.at("new").exists());
    }
    assert_refused_inside(&folders);
    folders.import("new").unwrap();
}

/// A store in the export would keep it from being imported again.
fn assert_refused_inside(folders: &Folders) {
    let before = contents(&folders.at("export"));
    std::os::unix::fs::symlink(folders.at("export"), folders.at("link")).unwrap();
    for name in ["export/new", "export/a/b", "none/../export/new", "link/new"] {
        assert!(matches!(folders.import(name), Err(ExportError::Refused(_))));
    }
    assert_eq!(contents(&folders.at("export")), before);
}

#[test]
fn v12a_05_a_newer_export_is_refused_by_its_version() {
    let (folders, _, _) = exported();
    // Whatever else it has, and however it is protected.
    let newer = json!({ "format": "anvaydb-export", "version": 2, "else": [] });
    fs::write(folders.at("export/manifest.json"), newer.to_string()).unwrap();
    let error = assert_refused(&folders, "newer");
    assert!(matches!(error, ExportError::Version { found: 2, supported: 1 }));
    let text = error.to_string();
    assert!(text.contains("version 2") && text.contains("version 1"), "{text}");
}

#[test]
fn v12a_06_what_another_import_has_left_is_not_taken_over() {
    let (folders, _, _) = exported();
    let (_, options) = failing_at(4, FaultPoint::AfterCommit);
    folders.import_as("new", Wanted { options, ..Wanted::default() }).unwrap_err();
    // As if this one had begun before the other, and opens the store after it.
    let store = Store::open(&folders.at("new"), Options { isolated: true, ..Options::default() });
    let store = store.unwrap();
    assert_eq!(store.tenants().unwrap().len(), 1);
    assert!(Importer::new(&store, Uuid::now_v7(), NOW).is_err());
}

/// Fails the write with this number, before or after it is on the disk.
fn failing_at(number: usize, point: FaultPoint) -> (Arc<AtomicUsize>, Options) {
    let writes = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&writes);
    let fault = move |reached: FaultPoint| {
        if reached == point && count.fetch_add(1, Ordering::Relaxed) == number {
            return Err(StoreError::Io(io::Error::other("stopped")));
        }
        Ok(())
    };
    (writes, Options { fault: Some(Box::new(fault)), ..Options::default() })
}

#[test]
fn v12a_06_an_import_that_stops_at_any_write_is_repeated() {
    let (folders, source, filled) = exported();
    let callers = [filled.agent.clone(), filled.person.clone()];
    let expected = answers(&source, &callers, &SUBJECTS);
    for point in [FaultPoint::BeforeFamily, FaultPoint::BeforeCommit, FaultPoint::AfterCommit] {
        let mut stopped = 0;
        loop {
            let (_, options) = failing_at(stopped, point);
            let done = folders.import_as("new", Wanted { options, ..Wanted::default() });
            if done.is_ok() {
                break;
            }
            assert_isolated(&folders);
            stopped += 1;
        }
        assert!(stopped >= 4, "{point:?} {stopped}");
        let store = open(&folders.at("new"));
        let callers = give_tokens(&store, filled.agent.tenant(), CALLERS);
        assert_eq!(answers(&store, &callers, &SUBJECTS), expected);
        drop(store);
        fs::remove_dir_all(folders.at("new")).unwrap();
    }
}

#[test]
fn v12a_07_an_export_that_fails_leaves_nothing_to_import() {
    let (folders, source, _) = exported();
    fs::remove_file(folders.at("export/manifest.json")).unwrap();
    let error = assert_refused(&folders, "unfinished");
    assert!(error.to_string().contains("never ended"), "{error}");
    // Never over something else.
    let again = export(&source, None, &folders.at("export"), NOW);
    assert!(matches!(again, Err(ExportError::Refused(_))));
    assert!(folders.at("export/events.jsonl").exists());
    let newest = source.tenants().unwrap()[0];
    let newest = source.newest_change(newest).unwrap();
    drop(source);
    let source = open(&folders.at("data"));
    assert_eq!(source.newest_change(source.tenants().unwrap()[0]).unwrap(), newest);
    export(&source, None, &folders.at("next"), NOW).unwrap();
    let mut first = records(&folders.at("export"));
    first.retain(|name, _| !name.starts_with("manifest"));
    assert_eq!(records(&folders.at("next")), first);
}

#[test]
fn v12a_09_folders_in_use_are_refused() {
    let (folders, source, _) = exported();
    let running = Store::open(&folders.at("data"), Options::default());
    assert!(matches!(running, Err(StoreError::Locked)));
    let tenant = source.tenants().unwrap()[0];
    let newest = source.newest_change(tenant).unwrap();
    // Into a store, whether it is open or not.
    assert!(folders.import("data").is_err());
    drop(source);
    assert!(folders.import("data").is_err());
    let source = open(&folders.at("data"));
    assert_eq!(source.newest_change(tenant).unwrap(), newest);
    fs::create_dir(folders.at("other")).unwrap();
    fs::write(folders.at("other/notes"), "mine").unwrap();
    assert!(folders.import("other").is_err());
    assert_eq!(fs::read(folders.at("other/notes")).unwrap(), b"mine");
    assert!(matches!(
        export(&source, None, &folders.at("other"), NOW),
        Err(ExportError::Refused(_))
    ));
    // One of several tenants has to be named.
    source.create_tenant().unwrap();
    let error = export(&source, None, &folders.at("next"), NOW).unwrap_err();
    assert!(error.to_string().contains(&tenant.to_string()), "{error}");
    assert!(!folders.at("next").exists());
    export(&source, Some(tenant), &folders.at("next"), NOW).unwrap();
    assert_eq!(records(&folders.at("next")), records(&folders.at("export")));
}

/// Kinds of records of which none may be damaged without notice, by family and first byte. The
/// one that is changed has the text in its key.
const RECORDS: [(&str, u8, &str); 20] = [
    ("access", 4, ""),
    ("events", 5, ""),
    ("events", 6, ""),
    ("events", 7, "the first"),
    ("changes", 9, ""),
    ("knowledge", 17, ""),
    ("knowledge", 18, ""),
    ("knowledge", 19, ""),
    ("knowledge", 20, ""),
    ("knowledge", 21, "shared"),
    ("knowledge", 23, ""),
    ("knowledge", 30, ""),
    ("knowledge", 31, ""),
    ("erasures", 25, ""),
    ("erasures", 26, ""),
    ("beliefs", 33, ""),
    ("beliefs", 34, ""),
    ("beliefs", 36, ""),
    ("beliefs", 38, ""),
    ("beliefs", 39, ""),
];
/// Of these, nothing names a lost one, or an import makes it again from the others.
const UNNAMED: [u8; 4] = [4, 19, 30, 39];

#[test]
fn v12a_11_a_damaged_store_is_not_exported() {
    let (folders, source, _) = exported();
    purge(&source);
    drop(source);
    for (family, kind, text) in RECORDS {
        for lost in [false, true] {
            if lost && UNNAMED.contains(&kind) {
                continue;
            }
            let db = database(&folders.at("data"));
            let handle = db.cf_handle(family).unwrap();
            let mode = rocksdb::IteratorMode::From(&[kind], rocksdb::Direction::Forward);
            let has_text = |key: &[u8]| String::from_utf8_lossy(key).contains(text);
            let mut entries = db.iterator_cf(handle, mode).map(Result::unwrap);
            let (key, value) = entries.find(|(key, _)| has_text(key)).unwrap();
            drop(entries);
            assert_eq!(key[0], kind, "{family}");
            if lost {
                db.delete_cf(handle, &key).unwrap();
            } else {
                db.put_cf(handle, &key, b"\x01{").unwrap();
            }
            drop(db);
            let done = export(&open(&folders.at("data")), None, &folders.at("bad"), NOW);
            assert!(done.is_err(), "{family} {kind} {lost}");
            assert!(!folders.at("bad").exists());
            let db = database(&folders.at("data"));
            db.put_cf(db.cf_handle(family).unwrap(), &key, value).unwrap();
        }
    }
    export(&open(&folders.at("data")), None, &folders.at("good"), NOW).unwrap();
    assert_eq!(records(&folders.at("good")), records(&folders.at("export")));
}

#[test]
fn v12a_03_no_hash_of_an_erased_event_is_exported() {
    let folders = Folders::new();
    let source = open(&folders.at("data"));
    let caller = agent(&source);
    let secret = CaptureRequest { idempotency_key: Some("key".into()), ..request("secret") };
    let event_id = source.capture(&caller, &secret, || NOW).unwrap().event_id;
    let hash = hex(secret.fingerprint().unwrap().as_bytes());
    drop(source);
    // Without the event, its erasure does not find the key.
    let db = database(&folders.at("data"));
    let events = db.cf_handle("events").unwrap();
    let mode = rocksdb::IteratorMode::From(&[5], rocksdb::Direction::Forward);
    let (key, _) = db.iterator_cf(events, mode).next().unwrap().unwrap();
    assert_eq!(key[0], 5);
    db.delete_cf(events, key).unwrap();
    drop(db);
    let source = open(&folders.at("data"));
    erase(&source, &caller, &[event_id]);
    purge(&source);
    folders.export(&source);
    let keys = fs::read_to_string(folders.at("export/event_keys.jsonl")).unwrap();
    assert!(keys.contains(&event_id.to_string()) && !keys.contains(&hash), "{keys}");
    folders.import("new").unwrap();
}

type Entries = Vec<(Vec<u8>, Vec<u8>)>;

/// Changes the entries of a family, and returns why they cannot be exported. Afterwards all is
/// as it was.
fn refusal(folders: &Folders, family: &str, change: impl FnOnce(&mut Entries)) -> String {
    let replace = |old: &Entries, new: &Entries| {
        let db = database(&folders.at("data"));
        let handle = db.cf_handle(family).unwrap();
        for (key, _) in old {
            db.delete_cf(handle, key).unwrap();
        }
        for (key, value) in new {
            db.put_cf(handle, key, value).unwrap();
        }
    };
    let before: Entries = {
        let db = database(&folders.at("data"));
        let entries = db.iterator_cf(db.cf_handle(family).unwrap(), rocksdb::IteratorMode::Start);
        entries.map(Result::unwrap).map(|(key, value)| (key.into(), value.into())).collect()
    };
    let mut after = before.clone();
    change(&mut after);
    assert_ne!(after, before);
    replace(&before, &after);
    let done = export(&open(&folders.at("data")), None, &folders.at("bad"), NOW);
    replace(&after, &before);
    done.expect_err("exported").to_string()
}

/// What is there twice, or in the place of another, would be left out or give away too much.
#[test]
fn v12a_11_records_in_a_wrong_place_are_not_exported() {
    let (folders, source, filled) = exported();
    purge(&source);
    drop(source);
    let is_event = |key: &[u8]| key[0] == 5;
    // An erased event of which the contents are still there.
    let said = refusal(&folders, "events", |entries| {
        let (mut key, value) = entries.iter().find(|(key, _)| is_event(key)).unwrap().clone();
        let mut event: Value = serde_json::from_slice(&value[1..]).unwrap();
        event["event_id"] = json!(filled.erased[0]);
        event["request"]["idempotency_key"] = Value::Null;
        event["sequence"] = 4.into();
        let end = key.len() - 8;
        key[end..].copy_from_slice(&4_u64.to_be_bytes());
        entries.push((key, [b"\x01", event.to_string().as_bytes()].concat()));
    });
    assert!(said.contains("erased"), "{said}");
    // A grant for somebody else.
    let said = refusal(&folders, "access", |entries| {
        let grants: Vec<_> = (0..entries.len()).filter(|at| entries[*at].0[0] == 4).collect();
        entries[grants[0]].1 = entries[grants[1]].1.clone();
    });
    assert!(said.contains("in the place of another"), "{said}");
    // An event that is told to be where another one is.
    let said = refusal(&folders, "events", |entries| {
        let places: Vec<_> = (0..entries.len()).filter(|at| entries[*at].0[0] == 6).collect();
        entries[places[0]].1 = entries[places[1]].1.clone();
    });
    assert!(said.contains("another change"), "{said}");
    // A version that names an event that never was.
    let said = refusal(&folders, "knowledge", |entries| {
        let old = filled.events[0].to_string();
        for (_, value) in entries.iter_mut().filter(|(key, _)| [19, 20, 23].contains(&key[0])) {
            let text = String::from_utf8(value.clone()).unwrap();
            *value = text.replace(&old, "01a2b7f7-92c8-700f-9c7e-7787c82a0843").into_bytes();
        }
    });
    assert!(said.contains("a source is missing"), "{said}");
    export(&open(&folders.at("data")), None, &folders.at("good"), NOW).unwrap();
}

/// Changes the first record of a kind.
fn edit(entries: &mut Entries, kind: u8, change: impl FnOnce(&mut Value)) {
    let (_, value) = entries.iter_mut().find(|(key, _)| key[0] == kind).unwrap();
    let mut record: Value = serde_json::from_slice(&value[1..]).unwrap();
    change(&mut record);
    *value = [b"\x01", record.to_string().as_bytes()].concat();
}

#[test]
fn v12a_11_what_an_import_would_refuse_is_not_exported() {
    let (folders, source, _) = exported();
    purge(&source);
    drop(source);
    // What an import would refuse, so that the files could not be used.
    let said = refusal(&folders, "knowledge", |entries| {
        edit(entries, 19, |version| version["recorded"]["to"] = i64::MAX.into());
    });
    assert!(said.contains("has ended"), "{said}");
    for to in [json!(i64::MIN), Value::Null] {
        refusal(&folders, "knowledge", |entries| {
            edit(entries, 20, |version| version["recorded"]["to"] = to.clone());
        });
    }
    let said = refusal(&folders, "erasures", |entries| {
        edit(entries, 25, |erasure| erasure["last_change"] = 9_999.into());
    });
    assert!(said.contains("names no changes"), "{said}");
    export(&open(&folders.at("data")), None, &folders.at("good"), NOW).unwrap();
}

#[test]
fn v12a_07_a_failed_export_removes_only_its_own_files() {
    let (folders, source, _) = exported();
    // On a busy machine, an export can end before the other file is there.
    let (to, done) =
        (0..100).map(|round| foreign_file(&folders, &source, round)).find_map(|one| one).unwrap();
    assert!(matches!(done, Err(ExportError::Io(_))), "{done:?}");
    assert_eq!(contents(&to), [("manifest.json".to_owned(), b"mine".to_vec())].into());
}

/// Exports while somebody else puts a manifest there, unless that comes too late.
fn foreign_file(
    folders: &Folders, source: &Store, round: usize,
) -> Option<(PathBuf, Result<Exported, ExportError>)> {
    let to = folders.at(&format!("shared{round}"));
    std::thread::scope(|scope| {
        let export = scope.spawn(|| export(source, None, &to, NOW));
        while !to.join("grants.jsonl").exists() && !export.is_finished() {}
        let mine = fs::File::create_new(to.join("manifest.json"));
        let mine = mine.and_then(|mut file| io::Write::write_all(&mut file, b"mine"));
        let done = export.join().unwrap();
        mine.is_ok().then_some(done)
    })
    .map(|done| (to, done))
}

#[test]
fn v12a_06_an_import_does_not_replace_an_unfinished_restore() {
    let (folders, _, _) = exported();
    let id = Uuid::now_v7();
    drop(Isolation::begin(&folders.at("new"), id, "a restore".to_owned()).unwrap());
    fs::create_dir(folders.at("new/db")).unwrap();
    fs::write(folders.at("new/db/copied"), "a part").unwrap();
    assert!(folders.import("new").unwrap_err().to_string().contains("has not ended"));
    assert_eq!(fs::read(folders.at("new/db/copied")).unwrap(), b"a part");
    Isolation::begin(&folders.at("new"), id, "a restore".to_owned()).unwrap();
}

#[test]
fn v12a_04_an_export_in_an_unfinished_store_is_not_removed() {
    let (folders, _, _) = exported();
    let (_, options) = failing_at(4, FaultPoint::AfterCommit);
    folders.import_as("new", Wanted { options, ..Wanted::default() }).unwrap_err();
    let inside = folders.at("new/db/export");
    fs::rename(folders.at("export"), &inside).unwrap();
    let before = contents(&inside);
    let done = import(&inside, &folders.at("new"), Wanted::default(), NOW);
    assert!(matches!(done, Err(ExportError::Refused(_))));
    assert_eq!(contents(&inside), before);
}

#[test]
fn v12a_07_two_exports_to_one_folder_do_not_remove_each_other() {
    let (folders, source, _) = exported();
    for round in 0..20 {
        let to = folders.at(&format!("both{round}"));
        let done = std::thread::scope(|scope| {
            let both = [(); 2].map(|()| scope.spawn(|| export(&source, None, &to, NOW)));
            both.map(|one| one.join().unwrap())
        });
        assert_eq!(done.iter().filter(|done| done.is_ok()).count(), 1, "{done:?}");
        assert_eq!(records(&to), records(&folders.at("export")));
        Manifest::read(&to).unwrap();
    }
}

#[test]
fn v12a_11_a_vote_without_its_review_is_not_exported() {
    let folders = Folders::new();
    let source = open(&folders.at("data"));
    let caller = agent(&source);
    // Without a key, there is no hash that tells of the change.
    send_review(&source, &caller, &rejection());
    drop(source);
    let said = refusal(&folders, "events", |entries| {
        edit(entries, 5, |event| {
            event["request"]["content"] = json!({ "kind": "json", "data": { "note": "x" } });
        });
    });
    assert!(said.contains("the review of its event differ"), "{said}");
    let said = refusal(&folders, "beliefs", |entries| {
        edit(entries, 33, |vote| vote["decision"] = "approve".into());
    });
    assert!(said.contains("the review of its event differ"), "{said}");
}

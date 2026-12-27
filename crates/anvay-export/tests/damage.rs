//! Exports and imports that go wrong. See `verification/V12a/cases.md`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

#[path = "../../anvay-storage/tests/support/mod.rs"]
mod store;
mod support;

use std::fmt::Write;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{fs, io};

use anvay_core::CaptureRequest;
use anvay_export::{ExportError, Manifest, Wanted, export};
use anvay_storage::{FaultPoint, Importer, Options, Store, StoreError};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use store::erasures::{erase, purge};
use store::reviews::agent;
use store::{NOW, database, open, request};
use support::{CALLERS, Folders, SUBJECTS, answers, contents, exported, give_tokens, hex, records};
use uuid::Uuid;

/// Requires that no server opens what an import has left.
fn assert_isolated(folders: &Folders) {
    let opened = Store::open(&folders.at("new"), Options::default());
    assert!(matches!(opened, Err(StoreError::Isolated)));
}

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

/// Changes one file, with its checksums made to fit, as only a program would.
fn forge(folders: &Folders, name: &str, change: impl FnOnce(&mut Vec<Value>)) {
    let at = |name: &str| folders.at("export").join(name);
    let text = fs::read_to_string(at(name)).unwrap();
    let mut lines: Vec<Value> =
        text.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    change(&mut lines);
    let mut text = String::new();
    for line in &lines {
        writeln!(text, "{line}").unwrap();
    }
    fs::write(at(name), &text).unwrap();
    let mut manifest: Value =
        serde_json::from_slice(&fs::read(at("manifest.json")).unwrap()).unwrap();
    for entry in manifest["files"].as_array_mut().unwrap() {
        if entry["path"] == name {
            entry["records"] = lines.len().into();
            entry["bytes"] = text.len().into();
            entry["sha256"] = hex(&Sha256::digest(&text)).into();
        }
    }
    seal(folders, &manifest);
}

fn seal(folders: &Folders, manifest: &Value) {
    let manifest = manifest.to_string();
    let sum = format!("{}  manifest.json\n", hex(&Sha256::digest(&manifest)));
    fs::write(folders.at("export").join("manifest.json"), manifest).unwrap();
    fs::write(folders.at("export").join("manifest.sha256"), sum).unwrap();
}

/// A name, a file, and what somebody does to its lines.
type Forgery = (&'static str, &'static str, fn(&mut Vec<Value>));

const FORGERIES: [Forgery; 28] = [
    ("a gap in the log", "changes.jsonl", |lines| drop(lines.remove(1))),
    ("an event twice", "events.jsonl", |lines| lines.push(lines[0].clone())),
    ("another number", "events.jsonl", |lines| lines[0]["sequence"] = 2.into()),
    ("no content", "events.jsonl", |lines| lines[0]["request"]["content"]["text"] = "".into()),
    ("no vote", "events.jsonl", |lines| {
        for line in lines {
            line["vote"] = Value::Null;
        }
    }),
    ("a new field", "events.jsonl", |lines| lines[0]["more"] = 1.into()),
    ("an unknown actor", "events.jsonl", |lines| lines[0]["actor"] = "user:new".into()),
    ("a missing event", "events.jsonl", |lines| drop(lines.remove(0))),
    ("another subject", "claims.jsonl", |lines| lines[0]["claim"]["subject"] = "x".into()),
    ("a missing claim", "claims.jsonl", |lines| drop(lines.remove(0))),
    ("an endless one", "versions.jsonl", |lines| {
        lines.last_mut().unwrap()["version"]["recorded"]["to"] = Value::Null;
    }),
    ("another subject", "beliefs.jsonl", |lines| lines[0]["subject"] = "x".into()),
    ("an unknown review", "policies.jsonl", |lines| {
        lines[0]["reviews"][0] = json!("01a2b7f7-92c8-700f-9c7e-7787c82a0843");
    }),
    ("the key of another request", "event_keys.jsonl", |lines| {
        for line in lines {
            line["request"] = "00".repeat(32).into();
        }
    }),
    ("the key of another caller", "event_keys.jsonl", |lines| {
        for line in lines {
            line["actor"] = "user:lena".into();
        }
    }),
    ("the hash of an erased event", "event_keys.jsonl", |lines| {
        let erased = lines.iter_mut().find(|line| line["request"].is_null()).unwrap();
        erased["request"] = "00".repeat(32).into();
    }),
    ("a change of no fact", "fact_keys.jsonl", |lines| {
        lines[0]["claim_id"] = json!("01a2b7f7-92c8-700f-9c7e-7787c82a0843");
    }),
    ("a revision that never was", "fact_keys.jsonl", |lines| {
        let one = lines.iter_mut().find(|line| !line["revision"].is_null()).unwrap();
        one["revision"] = 99.into();
    }),
    ("an erasure of nothing", "erasures.jsonl", |lines| {
        lines[0]["last_change"] = (lines[0]["first_change"].as_u64().unwrap() - 1).into();
    }),
    ("an erasure of more", "erasures.jsonl", |lines| lines[0]["first_change"] = 1.into()),
    ("a policy without reviews", "policies.jsonl", |lines| lines[0]["reviews"] = json!([])),
    // The approval itself, which is an event but no review.
    ("a policy of another event", "policies.jsonl", |lines| {
        lines[0]["reviews"][0] = lines[0]["event_id"].clone();
    }),
    ("too many revisions", "claims.jsonl", |lines| lines[0]["revision"] = u64::MAX.into()),
    ("too many revisions", "forgotten.jsonl", |lines| lines[0]["revision"] = u64::MAX.into()),
    ("claims without a version", "versions.jsonl", Vec::clear),
    ("votes without a belief", "beliefs.jsonl", Vec::clear),
    ("a removed event that is there", "changes.jsonl", |lines| {
        let event = lines[0]["change"]["insert"]["event_id"].clone();
        let claim = lines.iter_mut().rev().find(|line| !line["change"]["remove"].is_null());
        claim.unwrap()["change"] = json!({ "remove": { "event_id": event } });
    }),
    ("no first change", "erasures.jsonl", |lines| lines[0]["first_change"] = 0.into()),
];

#[test]
fn v12a_04_records_that_do_not_fit_are_refused() {
    for (what, name, change) in FORGERIES {
        let (folders, _, _) = exported();
        forge(&folders, name, change);
        let error = folders.import("new").expect_err(what);
        assert!(!matches!(error, ExportError::Refused(_)), "{what}: {error}");
        assert_isolated(&folders);
        // The right one can go to the same folder.
        fs::remove_dir_all(folders.at("export")).unwrap();
        folders.export(&open(&folders.at("data")));
        folders.import("new").unwrap();
    }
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

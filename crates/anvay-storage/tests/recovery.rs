//! Startup after damage to the write-ahead log.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use std::fs;
use std::path::Path;

use anvay_core::{CaptureRequest, Content};
use anvay_storage::{Options, RecordCounts, Store, StoreError};
use support::{NOW, login, open, request, tenant_with_access};

/// Stores 20 events, then returns the live WAL's path and content.
fn store_with_wal(dir: &Path) -> (std::path::PathBuf, Vec<u8>) {
    let store = open(dir);
    tenant_with_access(&store, "t1");
    for index in 0..20 {
        let key = Some(format!("k{index}"));
        let request = CaptureRequest { idempotency_key: key, ..request("a") };
        store.capture(&login(&store, "t1"), &request, || NOW).unwrap();
    }
    drop(store);
    let files = fs::read_dir(dir.join("db")).unwrap().map(|entry| entry.unwrap().path());
    let logs = files.filter(|path| path.extension().is_some_and(|extension| extension == "log"));
    let path = logs.max_by_key(|path| fs::metadata(path).unwrap().len()).unwrap();
    let bytes = fs::read(&path).unwrap();
    (path, bytes)
}

fn newest_log(dir: &Path) -> std::path::PathBuf {
    let files = fs::read_dir(dir.join("db")).unwrap().map(|entry| entry.unwrap().path());
    files.filter(|path| path.extension().is_some_and(|e| e == "log")).max().unwrap()
}

/// Reopens the store and adds events, then returns the live WAL's path and content.
fn store_with_more(dir: &Path, count: usize, size: usize) -> (std::path::PathBuf, Vec<u8>) {
    let store = open(dir);
    for index in 0..count {
        let content = Content::Text { text: "x".repeat(size) };
        let key = Some(format!("more{index}"));
        let request = CaptureRequest { content, idempotency_key: key, ..request("a") };
        store.capture(&login(&store, "t1"), &request, || NOW).unwrap();
    }
    drop(store);
    let path = newest_log(dir);
    let bytes = fs::read(&path).unwrap();
    (path, bytes)
}

#[test]
fn a_damaged_log_stops_startup_instead_of_dropping_events() {
    let dir = tempfile::tempdir().unwrap();
    let (path, mut bytes) = store_with_wal(dir.path());
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0xFF;
    fs::write(path, bytes).unwrap();
    assert!(Store::open(dir.path(), Options::default()).is_err());
}

#[test]
fn a_torn_final_record_does_not_stop_startup() {
    let dir = tempfile::tempdir().unwrap();
    let (path, bytes) = store_with_wal(dir.path());
    fs::write(path, &bytes[..bytes.len() - 5]).unwrap();
    let store = open(dir.path());
    let counts = store.record_counts(login(&store, "t1").tenant()).unwrap();
    // The damaged batch is dropped whole, never in part.
    assert_eq!(counts, RecordCounts { events: 19, receipts: 19, jobs: 19, changes: 19 });
    // Writing after that recovery must not make the next start look damaged.
    store.capture(&login(&store, "t1"), &request("a"), || NOW).unwrap();
    drop(store);
    let store = open(dir.path());
    assert_eq!(store.record_counts(login(&store, "t1").tenant()).unwrap().events, 20);
}

/// Where each record starts in a log smaller than one 32 KiB block.
fn record_offsets(log: &[u8]) -> Vec<usize> {
    let (mut offsets, mut at) = (Vec::new(), 0);
    while at + 7 <= log.len() {
        offsets.push(at);
        at += 7 + usize::from(u16::from_le_bytes([log[at + 4], log[at + 5]]));
    }
    offsets
}

#[test]
fn a_damaged_record_length_stops_startup_instead_of_dropping_events() {
    let dir = tempfile::tempdir().unwrap();
    let (path, bytes) = store_with_wal(dir.path());
    let offsets = record_offsets(&bytes);
    // Every record but the last, whose damage looks like a torn write.
    for offset in &offsets[..offsets.len() - 1] {
        let mut damaged = bytes.clone();
        damaged[offset + 5] = 0x7F;
        fs::write(&path, damaged).unwrap();
        let result = Store::open(dir.path(), Options::default());
        assert!(matches!(result, Err(StoreError::Inconsistent(_))), "record at {offset}");
    }
    fs::write(path, bytes).unwrap();
    let store = open(dir.path());
    assert_eq!(store.record_counts(login(&store, "t1").tenant()).unwrap().events, 20);
}

#[test]
fn a_log_spanning_many_blocks_reopens_and_still_detects_damage() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let tenant = tenant_with_access(&store, "t1");
    for index in 0..40_usize {
        let content = Content::Text { text: "x".repeat(1 + index * 1_999) };
        let key = Some(format!("k{index}"));
        let request = CaptureRequest { content, idempotency_key: key, ..request("a") };
        store.capture(&login(&store, "t1"), &request, || NOW).unwrap();
    }
    drop(store);
    let logs = fs::read_dir(dir.path().join("db")).unwrap().map(|entry| entry.unwrap().path());
    let path = logs.filter(|path| path.extension().is_some_and(|e| e == "log")).max().unwrap();
    let bytes = fs::read(&path).unwrap();
    // Each block starts with a record header, so this damages a length field.
    let last_block = (bytes.len() - 1) / 32_768 * 32_768;
    let mut damaged = bytes.clone();
    damaged[last_block - 32_768 + 5] ^= 0x40;
    fs::write(&path, damaged).unwrap();
    assert!(Store::open(dir.path(), Options::default()).is_err());
    fs::write(&path, &bytes).unwrap();
    // Large events span blocks. An older log cut between two pieces of one ends
    // in a valid piece, but is still missing part of an event.
    let older = path.with_file_name("000001.log");
    fs::write(&older, &bytes[..last_block]).unwrap();
    let result = Store::open(dir.path(), Options::default());
    assert!(matches!(result, Err(StoreError::Inconsistent(_))));
    fs::remove_file(older).unwrap();
    assert_eq!(open(dir.path()).record_counts(tenant).unwrap().events, 40);
}

#[test]
fn a_torn_log_followed_by_a_newer_log_with_events_is_damage() {
    let dir = tempfile::tempdir().unwrap();
    let (path, bytes) = store_with_wal(dir.path());
    let older = path.with_file_name("000001.log");
    fs::write(&older, &bytes[..bytes.len() - 5]).unwrap();
    let result = Store::open(dir.path(), Options::default());
    assert!(matches!(result, Err(StoreError::Inconsistent(_))));
    fs::remove_file(older).unwrap();
    // An empty newer log holds nothing that could have been acknowledged.
    fs::write(&path, &bytes[..bytes.len() - 5]).unwrap();
    fs::write(path.with_file_name("999999.log"), []).unwrap();
    assert!(Store::open(dir.path(), Options::default()).is_ok());
}

#[test]
fn a_missing_live_log_stops_startup_even_if_an_older_one_remains() {
    let dir = tempfile::tempdir().unwrap();
    store_with_wal(dir.path());
    // The second session moves everything so far out of the log and starts a new one.
    let (live, bytes) = store_with_more(dir.path(), 1, 1);
    fs::remove_file(&live).unwrap();
    let older = live.with_file_name("000001.log");
    for remaining in [false, true] {
        if remaining {
            fs::write(&older, []).unwrap();
        }
        let result = Store::open(dir.path(), Options::default());
        assert!(matches!(result, Err(StoreError::Inconsistent(_))), "older log: {remaining}");
    }
    fs::remove_file(older).unwrap();
    fs::write(live, bytes).unwrap();
    let store = open(dir.path());
    assert_eq!(store.record_counts(login(&store, "t1").tenant()).unwrap().events, 21);
}

#[test]
fn the_required_log_moves_on_when_the_database_starts_a_new_one() {
    let dir = tempfile::tempdir().unwrap();
    let (first, _) = store_with_wal(dir.path());
    // More than RocksDB keeps in memory before it switches logs.
    let (live, bytes) = store_with_more(dir.path(), 80, 1_000_000);
    assert!(live.file_name() > first.file_name());
    fs::remove_file(&live).unwrap();
    assert!(Store::open(dir.path(), Options::default()).is_err());
    fs::write(live, bytes).unwrap();
    // Other column families still need the older log, so losing it is caught too.
    let older = fs::read_dir(dir.path().join("db"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "log"))
        .min()
        .unwrap();
    assert_ne!(older, newest_log(dir.path()));
    let bytes = fs::read(&older).unwrap();
    fs::remove_file(&older).unwrap();
    assert!(Store::open(dir.path(), Options::default()).is_err());
    fs::write(older, bytes).unwrap();
    let store = open(dir.path());
    assert_eq!(store.record_counts(login(&store, "t1").tenant()).unwrap().events, 100);
}

/// Fills the file with zeros from one offset to another.
fn blank(bytes: &[u8], from: usize, to: usize) -> Vec<u8> {
    let mut bytes = bytes.to_vec();
    bytes[from..to].fill(0);
    bytes
}

#[test]
fn a_final_write_with_a_page_that_never_reached_the_disk_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let (path, before) = store_with_wal(dir.path());
    let start = before.len();
    let store = open(dir.path());
    let large = Content::Text { text: "x".repeat(150_000) };
    let request = CaptureRequest { content: large, idempotency_key: None, ..request("a") };
    store.capture(&login(&store, "t1"), &request, || NOW).unwrap();
    drop(store);
    let live = newest_log(dir.path());
    let bytes = fs::read(&live).unwrap();
    // Opening the store moves earlier writes out of the log, so put some before it.
    assert_ne!(live, path);
    assert!(start > 0);
    let last_block = (bytes.len() - 1) / 32_768 * 32_768;
    let pages = (4_096..bytes.len() - 4_096).step_by(4_096).filter(|page| *page != last_block);
    let mut cases: Vec<_> = pages.map(|page| (page, page + 4_096)).collect();
    cases.push((40_960, 81_920));
    for (from, to) in cases {
        let copy = tempfile::tempdir().unwrap();
        let copied = std::process::Command::new("cp")
            .arg("-a")
            .arg(dir.path().join("."))
            .arg(copy.path())
            .status();
        assert!(copied.unwrap().success());
        fs::write(newest_log(copy.path()), blank(&bytes, from, to)).unwrap();
        let store = open(copy.path());
        let caller = login(&store, "t1");
        assert_eq!(store.record_counts(caller.tenant()).unwrap().events, 20, "{from}");
        store.capture(&caller, &support::request("a"), || NOW).unwrap();
        drop(store);
        let store = open(copy.path());
        assert_eq!(store.record_counts(caller.tenant()).unwrap().events, 21, "{from}");
    }
}

#[test]
fn startup_stops_if_a_lost_page_may_have_held_other_confirmed_writes() {
    let dir = tempfile::tempdir().unwrap();
    let (path, small) = store_with_wal(dir.path());
    let refused = |path: &Path, bytes: Vec<u8>, case: &str| {
        fs::write(path, bytes).unwrap();
        assert!(Store::open(dir.path(), Options::default()).is_err(), "{case}");
    };
    let last_page = (small.len() - 1) / 4_096 * 4_096;
    for pages in 0..3 {
        let from = last_page - pages * 4_096;
        refused(&path, blank(&small, from, small.len()), &format!("{pages} more pages"));
    }
    // One changed byte in the last confirmed write, before an unfinished one.
    let mut changed = small.clone();
    let last = small.len() - 20;
    changed[last] ^= 1;
    changed.resize(small.len() + 8_192, 0);
    refused(&path, changed, "changed byte");
}

#[test]
fn a_torn_write_beside_others_is_dropped_only_if_they_are_all_still_there() {
    // Small writes, then a large one, all in one log.
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    tenant_with_access(&store, "t1");
    let mut start = 0;
    for index in 0..21 {
        let size = if index == 20 { 150_000 } else { 10 };
        start = fs::metadata(newest_log(dir.path())).unwrap().len();
        let content = Content::Text { text: "x".repeat(size) };
        let request = CaptureRequest { content, idempotency_key: None, ..request("a") };
        store.capture(&login(&store, "t1"), &request, || NOW).unwrap();
    }
    drop(store);
    let (path, start) = (newest_log(dir.path()), usize::try_from(start).unwrap());
    let bytes = fs::read(&path).unwrap();
    let page = start / 4_096 * 4_096;
    assert!(page < start && start + 7 < page + 4_096, "{start}");
    fs::write(&path, blank(&bytes, page, page + 4_096)).unwrap();
    assert!(Store::open(dir.path(), Options::default()).is_err());
    // An older log must be whole if a newer one holds the start of any write.
    let older = path.with_file_name("000001.log");
    fs::write(&older, &bytes[..start - 5]).unwrap();
    let newer = &bytes[start / 32_768 * 32_768 + 32_768..];
    fs::write(&path, [vec![0; 32_768], newer.to_vec()].concat()).unwrap();
    assert!(Store::open(dir.path(), Options::default()).is_err());
    fs::remove_file(older).unwrap();
    // The page as it was before the large write. Only that one is lost.
    fs::write(&path, blank(&bytes, start, page + 4_096)).unwrap();
    let store = open(dir.path());
    assert_eq!(store.record_counts(login(&store, "t1").tenant()).unwrap().events, 20);
}

#[test]
fn a_lost_page_or_changed_byte_before_the_final_write_is_still_damage() {
    let dir = tempfile::tempdir().unwrap();
    store_with_wal(dir.path());
    let (path, bytes) = store_with_more(dir.path(), 3, 100_000);
    let refused = |bytes: Vec<u8>, case: usize| {
        fs::write(&path, bytes).unwrap();
        let result = Store::open(dir.path(), Options::default());
        assert!(matches!(result, Err(StoreError::Inconsistent(_))), "{case}");
    };
    // Whole pages of the first two events.
    for page in (0..190_000).step_by(4_096) {
        refused(blank(&bytes, page, page + 4_096), page);
    }
    // One byte of the last event, which was acknowledged. Its last piece is the
    // exception, as for any final record.
    let last_block = (bytes.len() - 1) / 32_768 * 32_768;
    for at in (215_000..last_block).step_by(9_973) {
        let mut changed = bytes.clone();
        changed[at] ^= 1;
        refused(changed, at);
    }
    fs::write(&path, bytes).unwrap();
    let store = open(dir.path());
    assert_eq!(store.record_counts(login(&store, "t1").tenant()).unwrap().events, 23);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Loss {
    Deleted,
    /// Deleted, with an empty, higher-numbered file left behind.
    DeletedBesideNewer,
    Replaced,
    Truncated,
}

/// Damages the live log of a running store, then sends one more request with
/// `key`. Only `k1` is a retry.
fn capture_after_losing_the_log(write_first: bool, loss: Loss, key: &str) {
    let dir = tempfile::tempdir().unwrap();
    let capture = |store: &Store, key: &str| {
        let request = CaptureRequest { idempotency_key: Some(key.to_owned()), ..request("a") };
        store.capture(&login(store, "t1"), &request, || NOW)
    };
    let store = open(dir.path());
    tenant_with_access(&store, "t1");
    capture(&store, "k1").unwrap();
    drop(store);
    let store = open(dir.path());
    if write_first {
        capture(&store, "k2").unwrap();
    }
    let live = newest_log(dir.path());
    let bytes = fs::read(&live).unwrap();
    // An older log must not be mistaken for the one just written.
    fs::write(live.with_file_name("000001.log"), []).unwrap();
    if loss == Loss::Truncated {
        fs::File::options().write(true).open(&live).unwrap().set_len(0).unwrap();
    } else {
        fs::remove_file(&live).unwrap();
    }
    match loss {
        Loss::Replaced => fs::write(&live, [bytes, vec![0; 100_000]].concat()).unwrap(),
        Loss::DeletedBesideNewer => fs::write(live.with_file_name("999999.log"), []).unwrap(),
        Loss::Deleted | Loss::Truncated => {}
    }
    let case = format!("write_first {write_first}, {loss:?}, key {key}");
    assert!(matches!(capture(&store, key), Err(StoreError::Inconsistent(_))), "{case}");
    assert!(matches!(capture(&store, "k9"), Err(StoreError::WritesDisabled)), "{case}");
    drop(store);
    if loss == Loss::Deleted {
        let reopened = Store::open(dir.path(), Options::default());
        assert!(matches!(reopened, Err(StoreError::Inconsistent(_))), "{case}");
    }
}

#[test]
fn a_log_lost_while_running_stops_acknowledgements_of_writes_and_retries() {
    for write_first in [true, false] {
        for loss in [Loss::Deleted, Loss::DeletedBesideNewer, Loss::Replaced] {
            for key in ["k1", "k3"] {
                capture_after_losing_the_log(write_first, loss, key);
            }
        }
    }
    // A log that is still empty has nothing to lose, so this needs a write first.
    for key in ["k1", "k3"] {
        capture_after_losing_the_log(true, Loss::Truncated, key);
    }
}

#[test]
fn times_that_could_not_be_read_back_are_refused_before_storing() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let tenant = tenant_with_access(&store, "t1");
    for extreme in [i64::MIN, i64::MAX].map(anvay_core::Timestamp::from_micros) {
        let observed = CaptureRequest { observed_at: extreme, ..request("a") };
        let result = store.capture(&login(&store, "t1"), &observed, || NOW);
        assert!(matches!(result, Err(StoreError::Invalid(_))), "{result:?}");
        let result = store.capture(&login(&store, "t1"), &request("a"), || extreme);
        assert!(matches!(result, Err(StoreError::Inconsistent(_))), "{result:?}");
    }
    assert_eq!(store.record_counts(tenant).unwrap().events, 0);
    store.capture(&login(&store, "t1"), &request("a"), || NOW).unwrap();
}

#[test]
fn counts_taken_during_captures_agree_with_each_other() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let tenant = tenant_with_access(&store, "t1");
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            let sent = |key| CaptureRequest { idempotency_key: Some(key), ..request("a") };
            (0..300).for_each(|n| {
                store.capture(&login(&store, "t1"), &sent(format!("{n}")), || NOW).unwrap();
            });
        });
        while !writer.is_finished() {
            let RecordCounts { events, receipts, jobs, changes } =
                store.record_counts(tenant).unwrap();
            assert_eq!([receipts, jobs, changes], [events; 3]);
        }
    });
}

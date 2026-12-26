//! Startup after a power loss during a large write, and after lost pages.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use std::fs;
use std::path::Path;

use anvay_core::{CaptureRequest, Content};
use anvay_storage::{Options, Store, StoreError};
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

/// Fills the file with zeros from one offset to another.
fn blank(bytes: &[u8], from: usize, to: usize) -> Vec<u8> {
    let mut bytes = bytes.to_vec();
    bytes[from..to].fill(0);
    bytes
}

fn copy_folder(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_folder(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// A copy of a closed store in which this log has other content.
fn copy_with(dir: &Path, log: &Path, bytes: &[u8]) -> tempfile::TempDir {
    let copy = tempfile::tempdir().unwrap();
    copy_folder(dir, copy.path());
    fs::write(copy.path().join(log.strip_prefix(dir).unwrap()), bytes).unwrap();
    copy
}

#[test]
fn an_unfinished_first_write_since_a_start_is_dropped_whatever_is_missing() {
    for size in [10, 20_000, 100_000] {
        let dir = tempfile::tempdir().unwrap();
        store_with_wal(dir.path());
        let format = fs::read(dir.path().join("FORMAT")).unwrap();
        let (live, bytes) = store_with_more(dir.path(), 1, size);
        // As it was before the write could be confirmed.
        fs::write(dir.path().join("FORMAT"), format).unwrap();
        for page in (0..bytes.len()).step_by(4_096) {
            let end = (page + 4_096).min(bytes.len());
            let copy = copy_with(dir.path(), &live, &blank(&bytes, page, end));
            let store = open(copy.path());
            let events = store.record_counts(login(&store, "t1").tenant()).unwrap().events;
            assert_eq!(events, 20, "{size} {page}");
        }
    }
}

#[test]
fn a_repair_that_a_second_power_loss_cuts_short_is_finished_by_the_next_start() {
    let dir = tempfile::tempdir().unwrap();
    store_with_wal(dir.path());
    // The only write in its log, which FORMAT already names.
    let (live, bytes) = store_with_more(dir.path(), 1, 100_000);
    let torn = blank(&bytes, 40_960, 45_056);
    let events = |store: &Store| store.record_counts(login(store, "t1").tenant()).unwrap().events;
    let repaired = copy_with(dir.path(), &live, &torn);
    assert_eq!(events(&open(repaired.path())), 20);
    // If FORMAT cannot be changed, the log is not either.
    let stuck = copy_with(dir.path(), &live, &torn);
    fs::create_dir(stuck.path().join("FORMAT.tmp")).unwrap();
    assert!(Store::open(stuck.path(), Options::default()).is_err());
    assert_eq!(fs::read(newest_log(stuck.path())).unwrap(), torn);
    // Once it is, the log may have been emptied, or not.
    let format = fs::read(repaired.path().join("FORMAT")).unwrap();
    for log in [&torn[..], &[]] {
        let copy = copy_with(dir.path(), &live, log);
        fs::write(copy.path().join("FORMAT"), &format).unwrap();
        for _ in 0..2 {
            assert_eq!(events(&open(copy.path())), 20, "{}", log.len());
        }
        store_with_more(copy.path(), 2, 10);
        assert_eq!(events(&open(copy.path())), 22);
    }
}

#[test]
fn a_final_write_with_a_page_that_never_reached_the_disk_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let (live, bytes, starts) = store_with_sizes(dir.path(), &[10, 10, 150_000]);
    assert!(starts[2] < 4_096);
    // Without the first page of a block, it stays unclear what else is missing.
    let pages = (4_096..bytes.len() - 4_096).step_by(4_096).filter(|page| page % 32_768 != 0);
    let mut cases: Vec<_> = pages.map(|page| (page, page + 4_096)).collect();
    cases.push((40_960, 81_920));
    for (from, to) in cases {
        let copy = copy_with(dir.path(), &live, &blank(&bytes, from, to));
        let store = open(copy.path());
        let caller = login(&store, "t1");
        assert_eq!(store.record_counts(caller.tenant()).unwrap().events, 2, "{from}");
        store.capture(&caller, &support::request("a"), || NOW).unwrap();
        drop(store);
        let store = open(copy.path());
        assert_eq!(store.record_counts(caller.tenant()).unwrap().events, 3, "{from}");
    }
}

#[test]
fn a_log_that_held_a_confirmed_write_must_still_hold_one() {
    let dir = tempfile::tempdir().unwrap();
    let (path, bytes, _) = store_with_sizes(dir.path(), &[10]);
    for lost in [Vec::new(), vec![0; bytes.len()]] {
        fs::write(&path, lost).unwrap();
        let result = Store::open(dir.path(), Options::default());
        assert!(matches!(result, Err(StoreError::Inconsistent(_))));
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
    let mut starts = vec![0];
    while let Some(length) = small.get(starts[starts.len() - 1] + 4..).and_then(<[u8]>::first_chunk)
    {
        starts.push(starts[starts.len() - 1] + 7 + usize::from(u16::from_le_bytes(*length)));
    }
    // If the page starts in a header, this looks like a crash during the last write.
    let in_header = |from: usize| starts.iter().any(|start| (*start..start + 7).contains(&from));
    let pages: Vec<_> = (0..5).filter(|pages| !in_header(last_page - pages * 4_096)).collect();
    assert!(pages.len() >= 3, "{pages:?}");
    for pages in pages {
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

/// A new store with events of these sizes, all in one log. Returns its path and
/// content, and where each event starts.
fn store_with_sizes(dir: &Path, sizes: &[usize]) -> (std::path::PathBuf, Vec<u8>, Vec<usize>) {
    drop(open(dir));
    let store = open(dir);
    tenant_with_access(&store, "t1");
    let mut starts = Vec::new();
    for size in sizes {
        let length = fs::metadata(newest_log(dir)).unwrap().len();
        starts.push(usize::try_from(length).unwrap());
        let content = Content::Text { text: "x".repeat(*size) };
        let request = CaptureRequest { content, idempotency_key: None, ..request("a") };
        store.capture(&login(&store, "t1"), &request, || NOW).unwrap();
    }
    drop(store);
    let path = newest_log(dir);
    let bytes = fs::read(&path).unwrap();
    (path, bytes, starts)
}

#[test]
fn no_single_lost_page_ever_drops_more_than_the_last_write() {
    for sizes in [
        &[32_000, 10, 10, 100_000][..],
        &[33_000, 10, 10, 100_000],
        &[10, 40_000, 10, 70_000, 10, 10, 30_000, 10, 90_000],
        &[100_000, 10],
        &[10, 10, 20_000],
        &[10, 10],
        &[10],
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (path, bytes, _) = store_with_sizes(dir.path(), sizes);
        for page in (0..bytes.len()).step_by(4_096) {
            let end = (page + 4_096).min(bytes.len());
            let copy = copy_with(dir.path(), &path, &blank(&bytes, page, end));
            let Ok(store) = Store::open(copy.path(), Options::default()) else { continue };
            let events = store.record_counts(login(&store, "t1").tenant()).unwrap().events;
            assert!(events + 1 >= sizes.len(), "{sizes:?}, page {page}: {events}");
        }
    }
}

#[test]
fn a_torn_write_within_one_block_does_not_stop_startup() {
    let dir = tempfile::tempdir().unwrap();
    let (path, bytes, starts) = store_with_sizes(dir.path(), &[10, 10, 20_000]);
    assert!(bytes.len() < 32_768);
    for page in ((starts[2] / 4_096 + 1) * 4_096..bytes.len()).step_by(4_096) {
        let end = (page + 4_096).min(bytes.len());
        let copy = copy_with(dir.path(), &path, &blank(&bytes, page, end));
        let store = open(copy.path());
        let events = store.record_counts(login(&store, "t1").tenant()).unwrap().events;
        assert_eq!(events, 2, "{page}");
    }
}

#[test]
fn anything_after_the_last_piece_shows_that_a_large_write_was_finished() {
    let dir = tempfile::tempdir().unwrap();
    let (path, bytes, starts) = store_with_sizes(dir.path(), &[10, 100_000, 10]);
    let page = (starts[1] / 4_096 + 2) * 4_096;
    let lost = blank(&bytes, page, page + 4_096);
    let mut changed = lost.clone();
    let near_end = changed.len() - 20;
    changed[near_end] ^= 1;
    for bytes in [changed, lost[..lost.len() - 5].to_vec(), lost] {
        fs::write(&path, bytes).unwrap();
        assert!(Store::open(dir.path(), Options::default()).is_err());
    }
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

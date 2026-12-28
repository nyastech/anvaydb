#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod support;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anvay_core::ScopePath;
use anvay_index::{Progress, TextIndex, Unavailable};
use anvay_storage::{Identity, Store};
use support::*;
use tempfile::tempdir;
use uuid::Uuid;

#[test]
fn v05a_02_replaced_content_and_removed_events_are_not_found() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = tenant(&store, "token");
    let ids = ["old words", "going words", "staying words"].map(|t| capture(&store, &caller, t));
    let index = TextIndex::open(Arc::clone(&store), dir.path());
    catch_up(&index);
    store.replace_event(caller.tenant(), ids[0], text("new words")).unwrap();
    store.remove_event(caller.tenant(), ids[1]).unwrap();
    catch_up(&index);
    let mut found = find(&index, &caller, "words");
    found.sort_unstable();
    assert_eq!(found, [ids[0], ids[2]]);
    assert_eq!(
        (find(&index, &caller, "new"), find(&index, &caller, "old going")),
        (vec![ids[0]], vec![])
    );
    assert_eq!(index.position(caller.tenant()), Some(5));
    assert_matches_rebuild(&store, &index);
}

/// Changes the store until `stop`, and returns how often.
fn keep_changing(store: &Store, caller: &Identity, stop: &AtomicBool) -> usize {
    let mut ids = Vec::new();
    let mut changes = 0;
    while !stop.load(Ordering::Relaxed) || changes < 30 {
        ids.push(capture(store, caller, &format!("alpha added {changes}")));
        if changes % 3 == 0 {
            let words = text(&format!("alpha now {changes}"));
            store.replace_event(caller.tenant(), ids[changes / 2], words).unwrap();
        } else if changes % 3 == 1 {
            store.remove_event(caller.tenant(), ids.swap_remove(changes / 3)).unwrap();
        }
        changes += 1;
        // Still more than the disk of a real server could sync.
        std::thread::sleep(Duration::from_micros(500));
    }
    changes
}

#[test]
fn v05a_06_07_changes_and_searches_during_a_rebuild_are_exact() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = tenant(&store, "token");
    let old: Vec<Uuid> =
        (0..2_000).map(|n| capture(&store, &caller, &format!("base{} old", n % 9))).collect();
    let index = TextIndex::open(Arc::clone(&store), dir.path());
    let stop = AtomicBool::new(false);
    std::thread::scope(|threads| {
        let stopping = StopOnDrop(&stop);
        let changing = threads.spawn(|| keep_changing(&store, &caller, &stop));
        let searching = threads.spawn(|| {
            let scope = ScopePath::parse(SCOPE).unwrap();
            let (mut refused, mut answered) = (0, 0);
            while !stop.load(Ordering::Relaxed) {
                match index.search(caller.tenant(), &scope, "old", 5_000) {
                    Err(Unavailable) => refused += 1,
                    // Never a part of what was there before the rebuild began.
                    Ok(hits) => {
                        assert_eq!(hits.len(), old.len());
                        answered += 1;
                    }
                }
            }
            (refused, answered)
        });
        assert_eq!(index.step().unwrap(), Progress::Rebuilt);
        std::thread::sleep(Duration::from_millis(100));
        drop(stopping);
        assert!(changing.join().unwrap() >= 30);
        let (refused, answered) = searching.join().unwrap();
        assert!(refused > 0 && answered > 0, "{refused}, {answered}");
    });
    assert_matches_rebuild(&store, &index);
}

#[test]
fn v05a_09_random_changes_and_restarts_always_match_a_rebuild() {
    let dir = tempdir().unwrap();
    let mut store = open(dir.path());
    let callers = [tenant(&store, "one"), tenant(&store, "two")];
    let mut index = TextIndex::open(Arc::clone(&store), dir.path());
    let mut ids: [Vec<Uuid>; 2] = Default::default();
    let mut random = 20_261_224_u64;
    let mut restarts = 0;
    for step in 0..1_000 {
        random = random.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963);
        let (who, pick) = ((random >> 40) as usize % 2, (random >> 50) as usize);
        let (caller, own) = (&callers[who], &mut ids[who]);
        match (random >> 60) as usize {
            0..8 => own.push(capture(&store, caller, &format!("w{} w{}", pick % 40, step % 7))),
            8..11 if !own.is_empty() => {
                let id = own[pick % own.len()];
                store.replace_event(caller.tenant(), id, text(&format!("r{}", pick % 40))).unwrap();
            }
            11..13 if !own.is_empty() => {
                let id = own.swap_remove(pick % own.len());
                store.remove_event(caller.tenant(), id).unwrap();
            }
            13 if pick % 4 == 0 => {
                drop(index);
                drop(store);
                store = open(dir.path());
                index = TextIndex::open(Arc::clone(&store), dir.path());
                assert_matches_rebuild(&store, &index);
                restarts += 1;
            }
            _ => drop(index.step().unwrap()),
        }
    }
    assert!(restarts > 5, "{restarts}");
    assert_matches_rebuild(&store, &index);
    assert_eq!(index.entries().unwrap().len(), ids[0].len() + ids[1].len());
}

#[test]
fn v05b_01_an_index_that_follows_constant_changes_matches_a_rebuild() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = tenant(&store, "one");
    let index = TextIndex::open(Arc::clone(&store), dir.path());
    let done = AtomicBool::new(false);
    let left = std::thread::scope(|threads| {
        threads.spawn(|| {
            while !done.load(Ordering::Acquire) {
                index.step().unwrap();
            }
        });
        let mut ids = Vec::new();
        for n in 0..5_000 {
            ids.push(capture(&store, &caller, &format!("w{} w{}", n % 40, n % 7)));
            let other = n * 7_919 % ids.len();
            if n % 20 == 0 {
                store.replace_event(caller.tenant(), ids[other], text("other")).unwrap();
            } else if n % 33 == 0 {
                store.remove_event(caller.tenant(), ids.swap_remove(other)).unwrap();
            }
        }
        done.store(true, Ordering::Release);
        ids.len()
    });
    catch_up(&index);
    assert_matches_rebuild(&store, &index);
    assert_eq!(index.entries().unwrap().len(), left);
}

#[test]
fn v05a_07_the_old_index_answers_until_a_complete_new_one_replaces_it() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let caller = tenant(&store, "token");
    for n in 0..2_000 {
        capture(&store, &caller, &format!("base{} old", n % 9));
    }
    let index = TextIndex::open(Arc::clone(&store), dir.path());
    catch_up(&index);
    // Open files still answer, but nothing can be added to them.
    std::fs::remove_dir_all(dir.path().join("index")).unwrap();
    let new = capture(&store, &caller, "new");
    let stop = AtomicBool::new(false);
    std::thread::scope(|threads| {
        let stopping = StopOnDrop(&stop);
        let searching = threads.spawn(|| {
            let mut answered = 0;
            while !stop.load(Ordering::Relaxed) {
                // Also fails if the search is refused in between.
                assert_eq!(find(&index, &caller, "old").len(), 1_000);
                answered += 1;
            }
            answered
        });
        index.step().unwrap_err();
        assert_eq!(find(&index, &caller, "new"), Vec::<Uuid>::new());
        assert_eq!(index.step().unwrap(), Progress::Rebuilt);
        assert_eq!(find(&index, &caller, "new"), [new]);
        drop(stopping);
        assert!(searching.join().unwrap() > 0);
    });
    assert_matches_rebuild(&store, &index);
    assert_eq!(index.position(caller.tenant()), Some(2_001));
}

#[test]
fn v05a_11_a_backlog_of_one_tenant_does_not_hold_up_another() {
    let dir = tempdir().unwrap();
    let store = open(dir.path());
    let (large, small) = (tenant(&store, "large"), tenant(&store, "small"));
    let index = TextIndex::open(Arc::clone(&store), dir.path());
    catch_up(&index);
    for n in 0..1_000 {
        capture(&store, &large, &format!("alpha {n}"));
    }
    capture(&store, &small, "alpha");
    assert_eq!(index.step().unwrap(), Progress::Behind);
    assert_eq!(find(&index, &small, "alpha").len(), 1);
    assert!(index.position(large.tenant()).unwrap() < 1_000);
    // The server waits longer once nothing is left behind.
    assert!((0..10).any(|_| index.step().unwrap() == Progress::Applied));
    assert_eq!(index.position(large.tenant()), Some(1_000));
    assert_eq!(index.step().unwrap(), Progress::Idle);
    assert_matches_rebuild(&store, &index);
}

/// Not a test of its own: the process that the next test kills.
#[test]
fn crash_child() {
    let Ok(dir) = std::env::var("ANVAY_INDEX_CRASH_DIR") else { return };
    let store = open(Path::new(&dir));
    let caller = store.authenticate("token", NOW).unwrap();
    let index = TextIndex::open(Arc::clone(&store), Path::new(&dir));
    println!("\nstarted");
    let mut ids = Vec::new();
    for n in 0.. {
        ids.push(capture(&store, &caller, &format!("alpha w{n}")));
        if n % 5 == 4 {
            store.replace_event(caller.tenant(), ids[n / 2], text("alpha again")).unwrap();
        }
        index.step().unwrap();
        if n % 40 == 39 {
            // Makes kills during a rebuild as likely as any other.
            std::fs::remove_file(Path::new(&dir).join("index/text/LIVE")).unwrap();
            drop(TextIndex::open(Arc::clone(&store), Path::new(&dir)).step());
            return;
        }
    }
}

#[test]
fn v05a_03_kills_at_any_moment_leave_an_index_that_matches_a_rebuild() {
    let dir = tempdir().unwrap();
    drop(tenant(&open(dir.path()), "token"));
    let mut kills = BTreeMap::new();
    for round in 0..25_u64 {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["crash_child", "--exact", "--nocapture"])
            .env("ANVAY_INDEX_CRASH_DIR", dir.path())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        assert!(lines.any(|line| line.unwrap() == "started"));
        std::thread::sleep(Duration::from_millis(round * 37 % 400));
        child.kill().unwrap();
        let killed = !child.wait().unwrap().success();
        *kills.entry(killed).or_insert(0) += 1;

        let store = open(dir.path());
        let caller = store.authenticate("token", NOW).unwrap();
        let index = TextIndex::open(Arc::clone(&store), dir.path());
        assert_matches_rebuild(&store, &index);
        let ids = store.event_ids_after(caller.tenant(), None, 100_000).unwrap();
        assert_eq!(index.entries().unwrap().len(), ids.len(), "one result per event");
    }
    assert!(kills.get(&true).is_some_and(|count| *count >= 15), "{kills:?}");
}

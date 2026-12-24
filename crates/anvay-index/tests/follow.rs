#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anvay_core::{
    Action, CaptureRequest, Content, Grant, Modality, Principal, ScopePath, Timestamp,
};
use anvay_index::{Entry, Progress, TextIndex, Unavailable};
use anvay_storage::{Identity, Options, Store};
use tempfile::tempdir;
use uuid::Uuid;

const NOW: Timestamp = Timestamp::from_micros(1_000);
const SCOPE: &str = "org:demo/ws:a";

fn open(dir: &Path) -> Arc<Store> {
    Arc::new(Store::open(dir, Options::default()).unwrap())
}

fn tenant(store: &Store, token: &str) -> Identity {
    let actor = Principal::parse("agent:one").unwrap();
    let grant = Grant {
        principal: actor.clone(),
        scope: ScopePath::parse(SCOPE).unwrap(),
        action: Action::Capture,
        expires_at: None,
        revoked: false,
    };
    store.provision(Uuid::now_v7(), &actor, token, &[grant]).unwrap();
    store.authenticate(token, NOW).unwrap()
}

fn text(words: &str) -> Content {
    Content::Text { text: words.into() }
}

fn capture(store: &Store, caller: &Identity, words: &str) -> Uuid {
    let request = CaptureRequest {
        scope: ScopePath::parse(SCOPE).unwrap(),
        modality: Modality::Feedback,
        content: text(words),
        observed_at: NOW,
        labels: vec![],
        idempotency_key: None,
    };
    store.capture(caller, &request, || NOW).unwrap().event_id
}

fn catch_up(index: &TextIndex) {
    while index.step().unwrap() != Progress::Idle {}
}

fn find(index: &TextIndex, caller: &Identity, words: &str) -> Vec<Uuid> {
    let scope = ScopePath::parse(SCOPE).unwrap();
    let hits = index.search(caller.tenant(), &scope, words, 1_000).unwrap();
    hits.iter().map(|hit| hit.event_id).collect()
}

/// The entries of an index newly built from the same store.
fn rebuilt(store: &Arc<Store>) -> Vec<Entry> {
    let dir = tempdir().unwrap();
    let index = TextIndex::open(Arc::clone(store), dir.path());
    assert_eq!(index.step().unwrap(), Progress::Rebuilt);
    index.entries().unwrap()
}

fn assert_matches_rebuild(store: &Arc<Store>, index: &TextIndex) {
    catch_up(index);
    assert_eq!(index.entries().unwrap(), rebuilt(store));
}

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

fn live_folder(dir: &Path) -> std::path::PathBuf {
    let folders: Vec<_> = std::fs::read_dir(dir.join("index/text"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect();
    assert_eq!(folders.len(), 1, "{folders:?}");
    folders[0].clone()
}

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

/// Ends the helper threads even when a check fails, or the test would hang.
struct StopOnDrop<'a>(&'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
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
    assert_eq!(index.step().unwrap(), Progress::Applied);
    assert_eq!(find(&index, &small, "alpha").len(), 1);
    assert!(index.position(large.tenant()).unwrap() < 1_000);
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

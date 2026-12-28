//! Stores that the servers of earlier phases made. See `verification/V11/cases.md`, and
//! `scripts/verify/old_stores.py`, which made them.
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

#[path = "../../anvay-storage/tests/support/mod.rs"]
mod store;
mod support;

use std::collections::BTreeMap;
use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anvay_backup::Publisher;
use anvay_core::{Content, Decision, ScopePath, Timestamp};
use anvay_storage::{FaultPoint, Identity, Options, Question, Store, StoreError};
use serde_json::Value;
use sha2::{Digest, Sha256};
use store::erasures::purge;
use support::{Disks, assert_isolated, files, restore_newest};
use uuid::Uuid;

const OLD: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../anvay-storage/tests/fixtures");
const TOKEN: &str = "synthetic-token-of-the-upgrade-tests";
const SCOPE: &str = "org:demo/dept:sales/agent:prospector";
/// Those whose format this version knows.
const KNOWN: [&str; 7] =
    ["phase-2", "phase-3", "phase-4", "phase-5", "phase-6a", "phase-6b", "phase-6c"];
const NOW: Timestamp = Timestamp::from_micros(1_800_000_000_000_000);

/// Puts the store in this folder, and returns what was told to its server.
fn unpack(name: &str, to: &Path) -> Value {
    fs::create_dir_all(to).unwrap();
    let archive = format!("{OLD}/{name}.tar.gz");
    let done = Command::new("tar").args(["-xzf", &archive, "-C"]).arg(to).status().unwrap();
    assert!(done.success());
    serde_json::from_slice(&fs::read(format!("{OLD}/{name}.json")).unwrap()).unwrap()
}

/// What is in each file.
fn contents(folder: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    files(folder).into_iter().map(|file| (file.clone(), fs::read(file).unwrap())).collect()
}

fn login(store: &Store) -> Identity {
    store.authenticate(TOKEN, NOW).unwrap()
}

/// Requires all that the old server had confirmed, and nothing that it had erased.
fn assert_told(store: &Store, told: &Value) {
    let caller = login(store);
    let erased = told["erased"].as_array().unwrap();
    for event in told["events"].as_array().unwrap() {
        let id: Uuid = event["id"].as_str().unwrap().parse().unwrap();
        let found = store.event(&caller, id, || NOW).unwrap();
        assert_eq!(found.is_some(), !erased.contains(&event["id"]), "{event}");
        let Some(found) = found else { continue };
        let Content::Text { text } = found.request.content else { panic!("{event}") };
        assert_eq!(text, event["text"].as_str().unwrap());
    }
    let scope = ScopePath::parse(SCOPE).unwrap();
    for fact in told["facts"].as_array().unwrap() {
        let question = Question {
            subject: fact["subject"].as_str().unwrap().to_owned(),
            predicate: None,
            qualifiers: [].into(),
            valid_at: Some(NOW),
            known_at: None,
            limit: 10,
        };
        let claims = store.ask(&caller, &scope, &question, || NOW).unwrap().claims;
        assert_eq!(claims.len(), 1, "{fact}");
        let values: Vec<_> = claims[0].versions.iter().map(|version| &version.value).collect();
        assert_eq!(values, [&fact["value"]]);
    }
    let review = told["review"].as_str().unwrap().parse().unwrap();
    assert!(store.event(&caller, review, || NOW).unwrap().is_some());
    // Since phase 6b, reviews say something about their subject. Those from before do so too.
    let beliefs = store.belief_ids_after(caller.tenant(), None, 10).unwrap();
    assert_eq!(beliefs.len(), 1);
    for id in beliefs {
        let belief = store.belief(&caller, id, || NOW).unwrap().unwrap();
        assert_eq!(belief.sources(Decision::Reject).collect::<Vec<_>>(), [review]);
    }
}

/// Requires that a review with a known key is the one that is there, and that new ones work.
fn assert_goes_on(store: &Store, told: &Value) {
    let caller = login(store);
    let known = &told["events"][0];
    let request = |key: &str, text: &str| anvay_core::CaptureRequest {
        scope: ScopePath::parse(SCOPE).unwrap(),
        modality: anvay_core::Modality::Feedback,
        content: Content::Text { text: text.to_owned() },
        observed_at: Timestamp::parse_rfc3339("2026-12-23T06:00:00Z").unwrap(),
        labels: vec!["review".to_owned()],
        idempotency_key: Some(key.to_owned()),
    };
    let text = known["text"].as_str().unwrap();
    let again = store.capture(&caller, &request("key-0", text), || NOW).unwrap();
    assert_eq!(again.event_id.to_string(), known["id"].as_str().unwrap());
    let new = store.capture(&caller, &request("key-new", "New here."), || NOW).unwrap();
    assert!(store.event(&caller, new.event_id, || NOW).unwrap().is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn v11_04_a_store_of_each_earlier_version_goes_on_and_can_be_restored() {
    for name in KNOWN {
        let disks = Disks::new();
        let told = unpack(name, &disks.at("data"));
        let store = Arc::new(Store::open(&disks.at("data"), Options::default()).unwrap());
        assert_told(&store, &told);
        let mut publisher = Publisher::new(Arc::clone(&store), disks.places());
        publisher.publish().await.unwrap();
        anvay_backup::back_up(&store, &disks.places(), 7, NOW, &mut publisher).await.unwrap();
        // Erased after the checkpoint, which still has it.
        let mut told = told;
        let gone = told["events"][5]["id"].clone();
        let scope = ScopePath::parse(SCOPE).unwrap();
        let id = gone.as_str().unwrap().parse().unwrap();
        let erased = store.erase_events(&login(&store), &scope, &[id], || NOW);
        if name == "phase-6a" || name == "phase-6b" || name == "phase-6c" {
            erased.unwrap();
            told["erased"].as_array_mut().unwrap().push(gone);
        } else {
            // Access to erase came with phase 6, and an upgrade gives nobody more than before.
            assert!(matches!(erased, Err(StoreError::Denied)), "{name}");
        }
        publisher.publish().await.unwrap();
        assert_goes_on(&store, &told);
        drop((publisher, store));
        restore_newest(&disks.places(), &disks.at("new")).await.unwrap();
        let restored = Store::open(&disks.at("new"), Options::default()).unwrap();
        assert_told(&restored, &told);
        assert_goes_on(&restored, &told);
        purge(&restored);
        assert_told(&restored, &told);
    }
}

#[test]
fn v11_03_04_a_store_of_an_unknown_version_is_refused_without_a_change() {
    let disks = Disks::new();
    // Phase 1 was never released, and nothing reads what it wrote. The other is of the future.
    unpack("phase-1", &disks.at("first"));
    unpack("phase-6c", &disks.at("future"));
    let format = disks.at("future").join("FORMAT");
    let text = fs::read_to_string(&format).unwrap();
    fs::write(&format, text.replace("\"version\":2", "\"version\":3")).unwrap();
    for (name, version) in [("first", 1), ("future", 3)] {
        let before = contents(&disks.at(name));
        let refused = Store::open(&disks.at(name), Options::default()).err().unwrap();
        assert!(matches!(
            refused,
            StoreError::UnsupportedFormat { found, supported: 2 } if found == version
        ));
        assert_eq!(contents(&disks.at(name)), before);
    }
}

#[test]
fn v11_05_an_upgrade_that_is_stopped_at_any_write_ends_at_the_next_start() {
    let mut stops = 0;
    for name in KNOWN {
        let all = [FaultPoint::BeforeFamily, FaultPoint::BeforeCommit, FaultPoint::AfterCommit];
        for point in all {
            for nth in 1.. {
                let disks = Disks::new();
                let told = unpack(name, &disks.at("data"));
                let commits = AtomicUsize::new(0);
                let fault = move |at| {
                    let fails = at == point && commits.fetch_add(1, Ordering::Relaxed) + 1 == nth;
                    if fails { Err(StoreError::Inconsistent("stopped")) } else { Ok(()) }
                };
                let options = Options { fault: Some(Box::new(fault)), ..Options::default() };
                let stopped = Store::open(&disks.at("data"), options).is_err();
                let store = Store::open(&disks.at("data"), Options::default()).unwrap();
                assert_told(&store, &told);
                assert_goes_on(&store, &told);
                if !stopped {
                    break;
                }
                stops += 1;
            }
        }
    }
    // Each has at least the start of its ledger to write, and a family for it to make.
    assert!(stops >= 3 * KNOWN.len(), "{stops}");
}

#[tokio::test(flavor = "multi_thread")]
async fn v11_02_damage_changes_nothing_else_and_an_older_checkpoint_works() {
    let disks = Disks::new();
    let told = unpack("phase-6c", &disks.at("data"));
    let store = Arc::new(Store::open(&disks.at("data"), Options::default()).unwrap());
    let mut publisher = Publisher::new(Arc::clone(&store), disks.places());
    publisher.publish().await.unwrap();
    let mut ids = Vec::new();
    for _ in 0..2 {
        let kept = anvay_backup::back_up(&store, &disks.places(), 7, NOW, &mut publisher).await;
        ids.push(kept.unwrap().id);
    }
    drop((publisher, store));
    let of_newest = |file: &PathBuf| file.to_str().unwrap().contains(&ids[1].to_string());
    let mut damaged = files(&disks.at("checkpoints"));
    damaged.retain(|file| of_newest(file) && file.extension().is_some_and(|end| end == "sst"));
    let whole = fs::read(&damaged[0]).unwrap();
    let mut changed = whole.clone();
    changed[whole.len() / 2] ^= 1;
    for (at, bytes) in [&changed[..], &whole[..whole.len() - 1]].into_iter().enumerate() {
        fs::write(&damaged[0], bytes).unwrap();
        let before =
            ["data", "checkpoints", "ledger", "mark"].map(|name| contents(&disks.at(name)));
        let to = disks.at(&format!("new-{at}"));
        assert_isolated(&restore_newest(&disks.places(), &to).await, &to, "not as it was");
        let after = ["data", "checkpoints", "ledger", "mark"].map(|name| contents(&disks.at(name)));
        assert_eq!(before, after);
    }
    let older = anvay_backup::Wanted { checkpoint: Some(ids[0]), ..Default::default() };
    anvay_backup::restore(&disks.places(), &disks.at("older"), older).await.unwrap();
    assert_told(&Store::open(&disks.at("older"), Options::default()).unwrap(), &told);
}

#[tokio::test(flavor = "multi_thread")]
async fn v11_03_a_checkpoint_of_a_newer_version_is_refused_by_name() {
    let disks = Disks::new();
    unpack("phase-6c", &disks.at("data"));
    let store = Arc::new(Store::open(&disks.at("data"), Options::default()).unwrap());
    let mut publisher = Publisher::new(Arc::clone(&store), disks.places());
    publisher.publish().await.unwrap();
    anvay_backup::back_up(&store, &disks.places(), 7, NOW, &mut publisher).await.unwrap();
    drop((publisher, store));
    let end = |file: &PathBuf, end: &str| file.to_str().unwrap().ends_with(end);
    let manifest = files(&disks.at("checkpoints")).into_iter().find(|f| end(f, "manifest.json"));
    let hash = files(&disks.at("mark")).into_iter().find(|file| end(file, ".sha256")).unwrap();
    let manifest = manifest.unwrap();
    let newer = fs::read_to_string(&manifest).unwrap().replace("\"version\":1", "\"version\":9");
    // Its other fields can have changed too.
    let newer = newer.replace("\"server\":", "\"made_by\":");
    let of_newer = Sha256::digest(&newer).iter().fold(String::new(), |mut text, byte| {
        write!(text, "{byte:02x}").unwrap();
        text
    });
    fs::write(manifest, newer).unwrap();
    fs::write(hash, of_newer).unwrap();
    let refused = restore_newest(&disks.places(), &disks.at("new")).await.unwrap_err().to_string();
    assert!(refused.contains("has format 9") && refused.contains("this one knows 1"), "{refused}");
    assert!(!disks.at("new").exists());
}

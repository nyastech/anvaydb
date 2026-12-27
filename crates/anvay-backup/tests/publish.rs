//! Storing the ledger outside, through crashes and outages. See `verification/V10b/cases.md`.
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
// Each test tells one story from start to end.
#![allow(clippy::too_many_lines)]

#[path = "../../anvay-storage/tests/support/mod.rs"]
mod store;
mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use anvay_backup::{BackupError, Keys, Places, Publisher, SettingsError, Urls};
use anvay_core::Action;
use anvay_storage::{FaultPoint, Options, Store, StoreError};
use store::erasures::{purge, rewrite};
use store::{NOW, database, grant};
use support::bucket::keys;
use support::{ACTOR, Disks, Shop, copy_folder, files, restore_newest};

/// Requires that everything is stored outside, by restoring it.
async fn assert_stored(disks: &Disks, name: &str) {
    let mut shop = Shop::reopen(&disks.at("data"), disks.places());
    shop.publisher.publish().await.unwrap();
    assert_eq!(shop.store.pending_control().unwrap().changes, 0);
    let head = shop.store.control_head().unwrap();
    drop(shop);
    let marks = disks.at("mark");
    copy_folder(&marks, &disks.at("marks-before"));
    restore_newest(&disks.places(), &disks.at(name)).await.unwrap();
    let restored = Shop::reopen(&disks.at(name), disks.places());
    assert_eq!(restored.store.control_head().unwrap(), head);
    // So that the first store can go on.
    fs::remove_dir_all(&marks).unwrap();
    fs::rename(disks.at("marks-before"), marks).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_08_a_stop_at_any_write_of_the_store_loses_no_change() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    let tenant = shop.caller.tenant();
    shop.back_up(7).await.unwrap();
    drop(shop);
    let mut stopped = 0;
    for point in [FaultPoint::BeforeCommit, FaultPoint::AfterCommit] {
        for nth in 1..=3 {
            let commits = AtomicUsize::new(0);
            let fault = move |at| {
                let fails = at == point && commits.fetch_add(1, Ordering::Relaxed) + 1 == nth;
                if fails { Err(StoreError::Inconsistent("stopped")) } else { Ok(()) }
            };
            let options = Options { fault: Some(Box::new(fault)), ..Options::default() };
            let store = Store::open(&disks.at("data"), options).unwrap();
            let store = Arc::new(store);
            let mut publisher = Publisher::new(Arc::clone(&store), disks.places());
            let changed = store.put_grant(tenant, &grant(ACTOR, "org:demo/ws:c", Action::Recall));
            let stored = publisher.publish().await;
            stopped += usize::from(changed.is_err() || stored.is_err());
            drop((publisher, store));
            assert_stored(&disks, &format!("new-{point:?}-{nth}")).await;
        }
    }
    // The change itself and the note that it is stored: more is not written here.
    assert_eq!(stopped, 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_08_a_stop_between_the_ledger_and_the_mark_is_made_good() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.back_up(7).await.unwrap();
    shop.put(Action::Promote, false);
    shop.publisher.publish().await.unwrap();
    let parts = files(&disks.at("ledger"));
    drop(shop);
    // The mark was not made yet, and more has changed until the next start.
    fs::remove_file(disks.marks().last().unwrap()).unwrap();
    assert_stored(&disks, "new-1").await;
    assert_eq!(files(&disks.at("ledger")), parts);
    fs::remove_file(disks.marks().last().unwrap()).unwrap();
    let shop = Shop::reopen(&disks.at("data"), disks.places());
    shop.put(Action::Promote, true);
    drop(shop);
    assert_stored(&disks, "new-2").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_09_changes_during_an_outage_are_in_effect_and_pending() {
    for missing in ["ledger", "mark"] {
        let disks = Disks::new();
        let mut shop = Shop::new(&disks.at("data"), disks.places());
        let event = shop.capture("private words");
        shop.back_up(7).await.unwrap();
        fs::rename(disks.at(missing), disks.at("away")).unwrap();
        let erasure = shop.erase(event);
        shop.put(Action::Operate, true);
        assert!(matches!(shop.publisher.publish().await, Err(BackupError::Place { .. })));
        assert!(!disks.at(missing).exists());
        assert!(shop.store.event(&shop.caller, event, || NOW).unwrap().is_none());
        let denied = shop.store.failed_jobs(
            &shop.caller,
            &store::facts::scope(store::SCOPE),
            None,
            1,
            || NOW,
        );
        assert!(matches!(denied, Err(StoreError::Denied)));
        let pending = shop.store.pending_control().unwrap();
        assert_eq!(pending.changes, 2);
        assert!(pending.since.is_some());
        let number = shop.store.erasure(&shop.caller, erasure, || NOW).unwrap().unwrap();
        assert!(shop.store.is_pending(number.control_sequence).unwrap());
        fs::rename(disks.at("away"), disks.at(missing)).unwrap();
        shop.publisher.publish().await.unwrap();
        assert!(!shop.store.is_pending(number.control_sequence).unwrap());
        drop(shop);
        assert_stored(&disks, "new").await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_09_an_empty_place_for_the_mark_is_not_taken_for_a_new_one() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.publisher.publish().await.unwrap();
    fs::rename(disks.at("mark"), disks.at("away")).unwrap();
    fs::create_dir(disks.at("mark")).unwrap();
    // While it runs, and then at a start.
    assert!(shop.publisher.check().await.is_err());
    shop.put(Action::Promote, false);
    assert!(shop.publisher.publish().await.is_err());
    assert_eq!(shop.store.pending_control().unwrap().changes, 1);
    assert_eq!(disks.marks().len(), 0);
    drop(shop);
    let mut shop = Shop::reopen(&disks.at("data"), disks.places());
    let refused = shop.publisher.publish().await.unwrap_err().to_string();
    assert!(refused.contains("missing"), "{refused}");
    assert_eq!(disks.marks().len(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_10_a_late_mark_does_not_replace_a_newer_one() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.publisher.publish().await.unwrap();
    let mut other = Publisher::new(Arc::clone(&shop.store), disks.places());
    other.check().await.unwrap();
    shop.put(Action::Promote, false);
    other.publish().await.unwrap();
    let marks = disks.marks();
    let newest = fs::read(marks.last().unwrap()).unwrap();
    shop.put(Action::Promote, true);
    // This one still knows the mark before. The newest was made by the same copy of the store,
    // as if its answer had been lost, so it goes on from there.
    shop.publisher.publish().await.unwrap();
    assert_eq!(fs::read(marks.last().unwrap()).unwrap(), newest);
    assert_eq!(disks.marks().len(), marks.len() + 1);
    assert_eq!(shop.store.pending_control().unwrap().changes, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_11_an_old_copy_does_not_go_on() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.back_up(7).await.unwrap();
    // The first server still runs while its store is restored elsewhere.
    restore_newest(&disks.places(), &disks.at("new")).await.unwrap();
    // Its checkpoint would push out those of the new one, also if nothing has changed.
    let there = files(&disks.at("checkpoints"));
    let current = anvay_backup::covers(&shop.store, &shop.places, 0).await;
    assert!(matches!(current, Err(BackupError::Replaced)));
    assert!(matches!(shop.back_up(1).await, Err(BackupError::Replaced)));
    assert_eq!(files(&disks.at("checkpoints")), there);
    assert!(matches!(shop.publisher.check().await, Err(BackupError::Replaced)));
    shop.put(Action::Promote, false);
    assert!(matches!(shop.publisher.publish().await, Err(BackupError::Replaced)));
    drop(shop);
    let mut old = Shop::reopen(&disks.at("data"), disks.places());
    assert!(matches!(old.publisher.check().await, Err(BackupError::Replaced)));
    // A copy of the disk from before a change.
    copy_folder(&disks.at("new"), &disks.at("copy"));
    let mut new = Shop::reopen(&disks.at("new"), disks.places());
    new.put(Action::Promote, true);
    new.publisher.publish().await.unwrap();
    let mut copy = Shop::reopen(&disks.at("copy"), disks.places());
    assert!(matches!(copy.publisher.check().await, Err(BackupError::Replaced)));
    // What the first one wrote to the ledger since does not count.
    drop(new);
    restore_newest(&disks.places(), &disks.at("newer")).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_16_the_ledger_of_an_older_store_starts_where_it_is() {
    let disks = Disks::new();
    drop(Shop::new(&disks.at("data"), disks.places()));
    let mut old = database(&disks.at("data"));
    old.drop_cf("control").unwrap();
    for name in ["control_base", "control_head"] {
        old.delete_cf(old.cf_handle("meta").unwrap(), name).unwrap();
    }
    drop(old);
    let mut shop = Shop::reopen(&disks.at("data"), disks.places());
    let base = shop.store.control_base().unwrap();
    assert_eq!(base.sequence, shop.store.control_sequence().unwrap());
    assert!(base.sequence > 0);
    shop.back_up(7).await.unwrap();
    shop.put(Action::Promote, false);
    shop.publisher.publish().await.unwrap();
    drop(shop);
    let done = restore_newest(&disks.places(), &disks.at("new")).await.unwrap();
    assert_eq!(done.changes, 1);
    let shop = Shop::reopen(&disks.at("new"), disks.places());
    let scope = store::facts::scope(store::SCOPE);
    shop.store.check_access(&shop.caller, &scope, Action::Promote, || NOW).unwrap();
}

#[test]
fn v10b_17_places_that_are_not_apart_are_refused() {
    let disks = Disks::new();
    let data = disks.at("data");
    let refused = |backup: &str, ledger: &str, mark: &str| {
        let address = |url: &str| {
            let keys = if url.starts_with("s3:") {
                keys("id-1", "https://s3.example")
            } else {
                Keys::default()
            };
            (!url.is_empty()).then(|| (url.replace("ROOT", disks.at("").to_str().unwrap()), keys))
        };
        let urls = Urls { backup: address(backup), ledger: address(ledger), mark: address(mark) };
        Places::new(urls, &data).err()
    };
    std::os::unix::fs::symlink(disks.at("ledger"), disks.at("link")).unwrap();
    let (a, b, c) = ("file://ROOT/checkpoints", "file://ROOT/ledger", "file://ROOT/mark");
    assert!(refused(a, b, c).is_none());
    assert!(refused("", b, c).is_none());
    assert!(refused("s3://one/a", "s3://one/b", "s3://one/ab").is_none());
    for (backup, ledger, mark) in [
        (a, b, b),
        (a, b, "file://ROOT/ledger/mark"),
        (a, b, "file://ROOT/missing/../ledger"),
        (a, b, "file://ROOT/missing/deeper/../../data/mark"),
        (a, b, "file://ROOT/link/mark"),
        ("file://ROOT/data/backup", b, c),
        ("file://ROOT", b, c),
        ("s3://one/a", "s3://one/a/b", "s3://two"),
        ("s3://one", "s3://one/b", "s3://two"),
    ] {
        let error = refused(backup, ledger, mark);
        assert!(matches!(error, Some(SettingsError::Together(..))), "{error:?}");
    }
    for (backup, ledger, mark) in [(a, "", ""), (a, b, ""), ("", b, ""), ("", "", c)] {
        assert!(matches!(refused(backup, ledger, mark), Some(SettingsError::Incomplete)));
    }
    for wrong in
        ["ledger", "file://ledger", "file:///", "https://secret@host/x", "s3://", "s3://a b"]
    {
        let error = refused(a, wrong, c).unwrap();
        assert!(matches!(error, SettingsError::Address(_)), "{wrong}");
        assert!(!error.to_string().contains("secret"));
    }
    let of_bucket = |keys| {
        let urls = Urls {
            ledger: Some(("s3://one".into(), keys)),
            mark: Some(disks.url("mark")),
            backup: None,
        };
        Places::new(urls, &data).err().unwrap()
    };
    assert!(matches!(of_bucket(Keys::default()), SettingsError::Keys(_)));
    assert!(matches!(of_bucket(keys("id-1", "http://s3.example")), SettingsError::Plain(_)));
    for hidden in ["http://127.0.0.1:x@s3.example", "http://localhost@s3.example"] {
        assert!(matches!(of_bucket(keys("id-1", hidden)), SettingsError::Client(_)));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_19_work_goes_on_while_checkpoints_are_made() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    let (store, caller, ended) =
        (Arc::clone(&shop.store), shop.caller.clone(), Arc::new(AtomicBool::new(false)));
    let ending = Arc::clone(&ended);
    let work = std::thread::spawn(move || {
        let mut captured = Vec::new();
        while !ending.load(Ordering::Relaxed) {
            let id =
                store::erasures::capture(&store, &caller, &format!("review {}", captured.len()));
            assert!(store.event(&caller, id, || NOW).unwrap().is_some());
            if captured.len() % 3 == 0 {
                store::erasures::erase(&store, &caller, &[id]);
                purge(&store);
            }
            if captured.len() % 20 == 0 {
                // Waits for checkpoints, but fails for none.
                rewrite(&store).unwrap();
            }
            captured.push(id);
        }
        captured
    });
    for _ in 0..5 {
        shop.back_up(7).await.unwrap();
    }
    ended.store(true, Ordering::Relaxed);
    let captured = work.join().unwrap();
    assert!(captured.len() > 20, "{}", captured.len());
    shop.publisher.publish().await.unwrap();
    drop(shop);
    let done = restore_newest(&disks.places(), &disks.at("new")).await.unwrap();
    let restored = Shop::reopen(&disks.at("new"), disks.places());
    let found: Vec<_> = captured
        .iter()
        .map(|id| restored.store.event(&restored.caller, *id, || NOW).unwrap().is_some())
        .collect();
    let end = found.iter().rposition(|found| *found).unwrap();
    // Up to the checkpoint, exactly the erased ones are missing.
    for (at, found) in found[..=end].iter().enumerate() {
        assert_eq!(*found, at % 3 != 0, "{at} of {end}, {done:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_08_the_newest_of_many_marks_is_found_also_with_a_gap() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.publisher.publish().await.unwrap();
    // Each has to be found, or the next one would have a number that is taken.
    for many in disks.marks().len()..11 {
        shop.put(Action::Promote, many % 2 == 0);
        Publisher::new(Arc::clone(&shop.store), disks.places()).publish().await.unwrap();
        assert_eq!(disks.marks().len(), many + 1);
    }
    shop.put(Action::Promote, true);
    let marks = disks.marks();
    // One of those that the search looks at.
    fs::remove_file(&marks[6]).unwrap();
    let mut again = Publisher::new(Arc::clone(&shop.store), disks.places());
    again.publish().await.unwrap();
    assert_eq!(
        disks.marks().last().unwrap(),
        &marks[10].with_file_name(format!("{:020}.json", 12))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_09_a_ledger_that_was_lost_is_stored_again() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.back_up(7).await.unwrap();
    let lose = || {
        fs::remove_dir_all(disks.at("ledger")).unwrap();
        fs::create_dir(disks.at("ledger")).unwrap();
    };
    shop.put(Action::Promote, false);
    shop.publisher.publish().await.unwrap();
    // While it runs, and then before a start.
    lose();
    shop.put(Action::Promote, true);
    shop.publisher.publish().await.unwrap();
    let changes = restore_newest(&disks.places(), &disks.at("one")).await.unwrap().changes;
    assert_eq!(changes, 2);
    drop(shop);
    lose();
    let mut shop = Shop::reopen(&disks.at("one"), disks.places());
    shop.publisher.publish().await.unwrap();
    drop(shop);
    let changes = restore_newest(&disks.places(), &disks.at("two")).await.unwrap().changes;
    assert_eq!(changes, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_09_storing_a_lost_ledger_again_can_be_cut_off() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.back_up(7).await.unwrap();
    // More than one part can have.
    for number in 0..4500 {
        shop.put(Action::Promote, number % 2 == 0);
    }
    shop.publisher.publish().await.unwrap();
    let whole = shop.store.control_head().unwrap().sequence;
    let ledger = files(&disks.at("ledger")).pop().unwrap().parent().unwrap().to_owned();
    fs::remove_dir_all(&ledger).unwrap();
    fs::create_dir(&ledger).unwrap();
    shop.put(Action::Promote, true);
    // The second part cannot be stored: something else has its name.
    let first = shop.store.control_base().unwrap().sequence;
    let first = shop.store.control_after(first, 1024 * 1024).unwrap();
    let second = first.last().unwrap().sequence;
    let mut second = shop.store.control_after(second, 1024 * 1024).unwrap();
    second.retain(|entry| entry.sequence <= whole);
    let end = second.last().unwrap().head();
    let writer = shop.store.control_writer().unwrap().simple().to_string();
    let (from, to, hash) = (second.first().unwrap().sequence, end.sequence, end.hash);
    let taken = ledger.join(format!("{from:020}-{to:020}-{hash}-{writer}.jsonl"));
    fs::create_dir(&taken).unwrap();
    for _ in 0..2 {
        assert!(shop.publisher.publish().await.is_err());
        assert_eq!(shop.store.pending_control().unwrap().changes, 1);
    }
    fs::remove_dir(taken).unwrap();
    shop.publisher.publish().await.unwrap();
    drop(shop);
    let restored = restore_newest(&disks.places(), &disks.at("new")).await.unwrap();
    assert_eq!(restored.changes, 4501);
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_11_an_old_copy_stops_also_if_the_next_mark_was_lost() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.back_up(7).await.unwrap();
    let known = disks.marks().len();
    restore_newest(&disks.places(), &disks.at("new")).await.unwrap();
    let mut new = Shop::reopen(&disks.at("new"), disks.places());
    new.put(Action::Promote, true);
    new.publisher.publish().await.unwrap();
    fs::remove_file(&disks.marks()[known]).unwrap();
    let there = disks.marks();
    shop.put(Action::Promote, true);
    assert!(matches!(shop.publisher.publish().await, Err(BackupError::Replaced)));
    assert_eq!(disks.marks(), there);
    assert_eq!(shop.store.pending_control().unwrap().changes, 1);
    assert!(matches!(shop.publisher.check().await, Err(BackupError::Replaced)));
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_09_a_part_lost_from_the_middle_is_stored_again() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.back_up(7).await.unwrap();
    let before = files(&disks.at("ledger")).len();
    for number in 0..5 {
        shop.put(Action::Promote, number % 2 == 0);
        shop.publisher.publish().await.unwrap();
    }
    drop(shop);
    let whole = files(&disks.at("ledger"));
    fs::remove_file(&whole[before + 1]).unwrap();
    fs::remove_file(&whole[before + 2]).unwrap();
    let mut shop = Shop::reopen(&disks.at("data"), disks.places());
    shop.publisher.publish().await.unwrap();
    drop(shop);
    let restored = restore_newest(&disks.places(), &disks.at("new")).await.unwrap();
    assert_eq!(restored.changes, 5);
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_16_a_change_does_not_go_through_all_earlier_marks() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.publisher.publish().await.unwrap();
    // As if there had been 1,000 of them.
    let made = disks.marks();
    let first = &made[0];
    let number = |number: usize| format!("\"number\":{number},");
    let newest = fs::read_to_string(made.last().unwrap()).unwrap();
    let mark = newest.replace(&number(made.len()), &number(1000));
    assert_ne!(mark, newest);
    for number in made.len() + 1..1000 {
        fs::write(first.with_file_name(format!("{number:020}.json")), "").unwrap();
    }
    let (early, marks) = (first.parent().unwrap(), first.ancestors().nth(2).unwrap());
    let late = marks.join(format!("{:017}", 1));
    fs::create_dir(&late).unwrap();
    fs::write(late.join(format!("{:020}.json", 1000)), mark).unwrap();
    let mut publisher = Publisher::new(Arc::clone(&shop.store), disks.places());
    publisher.check().await.unwrap();
    // Going through these would fail.
    fs::set_permissions(early, fs::Permissions::from_mode(0o000)).unwrap();
    shop.put(Action::Promote, false);
    let result = publisher.publish().await;
    fs::set_permissions(early, fs::Permissions::from_mode(0o700)).unwrap();
    result.unwrap();
    assert_eq!(files(&late).len(), 2);
}

//! What a restore must not bring back. See `verification/V10b/cases.md`.
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

#[path = "../../anvay-storage/tests/support/mod.rs"]
mod store;
mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use anvay_backup::{BackupError, Cover, Places, Publisher, Urls, Wanted, restore};
use anvay_core::Action;
use anvay_storage::StoreError;
use store::NOW;
use store::erasures::{left_in_files, purge, rewrite};
use store::facts::scope;
use support::bucket::{Bucket, keys};
use support::{Disks, OTHER, Shop, assert_isolated, copy_folder, files, restore_newest};
use uuid::Uuid;

/// Is in time before the files are copied, but not after.
struct Late(usize);

impl Cover for Late {
    fn cover(&mut self, _: u64) -> impl Future<Output = Result<(), BackupError>> + Send {
        self.0 += 1;
        let late = BackupError::NoCheckpoint("late".to_owned());
        std::future::ready(if self.0 == 1 { Ok(()) } else { Err(late) })
    }
}

/// Makes a checkpoint, then erases a review and withdraws access, and stores that outside.
async fn lose_after_changes(shop: &mut Shop) -> (Uuid, Uuid) {
    let (kept, erased) = (shop.capture("kept words"), shop.capture("private words"));
    shop.back_up(7).await.unwrap();
    shop.erase(erased);
    shop.store.revoke_credential(OTHER).unwrap();
    shop.put(Action::Operate, true);
    shop.put(Action::Promote, false);
    shop.publisher.publish().await.unwrap();
    (kept, erased)
}

/// Requires what [`lose_after_changes`] left, in a restored store.
fn assert_restored(to: &Path, places: std::sync::Arc<Places>, kept: Uuid, erased: Uuid) {
    let shop = Shop::reopen(to, places);
    let found = |id| shop.store.event(&shop.caller, id, || NOW).unwrap().is_some();
    assert!(found(kept));
    assert!(!found(erased));
    assert!(matches!(shop.store.authenticate(OTHER, NOW), Err(StoreError::Denied)));
    let may = |action| shop.store.check_access(&shop.caller, &scope(store::SCOPE), action, || NOW);
    assert!(matches!(may(Action::Operate), Err(StoreError::Denied)));
    may(Action::Promote).unwrap();
    // The files of the checkpoint still have it, until it is purged like any other.
    let words: [&[u8]; 1] = [b"private words"];
    purge(&shop.store);
    assert!(rewrite(&shop.store).unwrap());
    assert_eq!(left_in_files(to, &words), [""; 0]);
    assert!(!found(erased));
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_01_02_neither_the_review_nor_the_access_returns() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    let (kept, erased) = lose_after_changes(&mut shop).await;
    drop(shop);
    let done = restore_newest(&disks.places(), &disks.at("new")).await.unwrap();
    assert_eq!(done.changes, 4);
    assert_restored(&disks.at("new"), disks.places(), kept, erased);
    // The restored store is one like any other, and goes on with the ledger.
    let mut shop = Shop::reopen(&disks.at("new"), disks.places());
    let late = shop.capture("late");
    shop.back_up(7).await.unwrap();
    shop.erase(late);
    shop.publisher.publish().await.unwrap();
    drop(shop);
    let done = restore_newest(&disks.places(), &disks.at("newer")).await.unwrap();
    assert_eq!(done.changes, 1);
    assert_restored(&disks.at("newer"), disks.places(), kept, erased);
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_03_04_06_a_ledger_and_mark_that_do_not_agree_isolate_the_store() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    let (kept, erased) = lose_after_changes(&mut shop).await;
    copy_folder(&disks.at("ledger"), &disks.at("older-ledger"));
    copy_folder(&disks.at("mark"), &disks.at("older-mark"));
    shop.put(Action::Promote, false);
    shop.publisher.publish().await.unwrap();
    drop(shop);
    let places = |ledger, mark| {
        let urls = Urls {
            backup: Some(disks.url("checkpoints")),
            ledger: Some(disks.url(ledger)),
            mark: Some(disks.url(mark)),
        };
        Places::new(urls, &disks.at("data")).unwrap().unwrap()
    };
    let to = disks.at("new");
    let older = restore_newest(&places("older-ledger", "mark"), &to).await;
    assert_isolated(&older, &to, "no intact entries");
    let missing = restore_newest(&places("ledger", "not-mounted"), &to).await;
    assert_isolated(&missing, &to, "cannot be used");
    fs::create_dir(disks.at("empty")).unwrap();
    let none = restore_newest(&places("ledger", "empty"), &to).await;
    assert_isolated(&none, &to, "no mark");
    // Without the mark, nothing tells whether the checkpoint is as it was made.
    for mark in ["not-mounted", "empty"] {
        restore_newest(&places("ledger", mark), &disks.at("other")).await.unwrap_err();
        assert!(!disks.at("other").exists());
    }
    let ahead = restore_newest(&places("ledger", "older-mark"), &to).await;
    assert_isolated(&ahead, &to, "1 changes after its mark");
    // Told to accept it, and also with the right mark, it goes on and ends.
    let accepted = Wanted { accept_unmarked: true, ..Wanted::default() };
    let other = disks.at("accepted");
    let done = restore(&places("ledger", "older-mark"), &other, accepted).await.unwrap();
    assert_eq!(done.changes, 5);
    let done = restore_newest(&places("ledger", "mark"), &to).await.unwrap();
    assert_eq!(done.changes, 5);
    assert_restored(&to, disks.places(), kept, erased);
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_05_a_changed_ledger_isolates_the_store() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.capture("a review");
    shop.back_up(7).await.unwrap();
    for action in [Action::Promote, Action::Recall, Action::Decide] {
        shop.put(action, true);
        shop.publisher.publish().await.unwrap();
    }
    drop(shop);
    let good = disks.at("good");
    copy_folder(&disks.at("ledger"), &good);
    let parts = files(&disks.at("ledger"));
    let last = parts.len() - 1;
    let read = |at: usize| fs::read_to_string(&parts[at]).unwrap();
    let changes: [&dyn Fn(); 5] = [
        &|| fs::remove_file(&parts[last - 1]).unwrap(),
        &|| fs::write(&parts[last], read(last).replace("true", "false")).unwrap(),
        &|| fs::write(&parts[last - 1], read(last)).unwrap(),
        &|| fs::write(&parts[last], read(last) + &read(last)).unwrap(),
        &|| fs::write(&parts[last], "").unwrap(),
    ];
    for (at, change) in changes.iter().enumerate() {
        change();
        let to = disks.at(&format!("new-{at}"));
        let refused = restore_newest(&disks.places(), &to).await;
        assert_isolated(&refused, &to, "no intact entries");
        fs::remove_dir_all(disks.at("ledger")).unwrap();
        copy_folder(&good, &disks.at("ledger"));
        assert_eq!(restore_newest(&disks.places(), &to).await.unwrap().changes, 3);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_05_the_ledger_of_another_store_isolates_the_store() {
    let (disks, foreign) = (Disks::new(), Disks::new());
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    lose_after_changes(&mut shop).await;
    let own = shop.store.store_id().to_string();
    let mut other = Shop::new(&foreign.at("data"), foreign.places());
    lose_after_changes(&mut other).await;
    // Under its own name, and then as if it were the one of this store.
    let theirs = foreign.at("ledger").join(other.store.store_id().to_string());
    drop((shop, other));
    fs::remove_dir_all(disks.at("ledger").join(&own)).unwrap();
    copy_folder(&foreign.at("ledger"), &disks.at("ledger"));
    let to = disks.at("new");
    let refused = restore_newest(&disks.places(), &to).await;
    assert_isolated(&refused, &to, "no intact entries");
    copy_folder(&theirs, &disks.at("ledger").join(&own));
    let refused = restore_newest(&disks.places(), &to).await;
    assert_isolated(&refused, &to, "no intact entries");
}

// Also on a runtime with one thread.
#[tokio::test]
async fn v10b_07_a_checkpoint_with_every_change_needs_nothing() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    let event = shop.capture("a review");
    shop.erase(event);
    let kept = shop.back_up(7).await.unwrap();
    let head = shop.store.control_head().unwrap();
    drop(shop);
    let done = restore_newest(&disks.places(), &disks.at("new")).await.unwrap();
    assert_eq!((done.checkpoint, done.changes), (kept.id, 0));
    let shop = Shop::reopen(&disks.at("new"), disks.places());
    assert_eq!(shop.store.control_head().unwrap(), head);
    assert_eq!(shop.store.unfinished_erasures().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_12_14_damaged_files_and_used_folders_are_refused() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.capture("a review");
    shop.back_up(7).await.unwrap();
    drop(shop);
    let to = disks.at("new");
    for file in files(&disks.at("checkpoints")) {
        if file.ends_with("manifest.json") {
            continue;
        }
        let whole = fs::read(&file).unwrap();
        let mut changed = whole.clone();
        if let Some(byte) = changed.last_mut() {
            *byte ^= 1;
            fs::write(&file, changed).unwrap();
            assert_isolated(&restore_newest(&disks.places(), &to).await, &to, "not as it was");
            fs::write(&file, &whole[1..]).unwrap();
            assert_isolated(&restore_newest(&disks.places(), &to).await, &to, "not as it was");
        }
        fs::remove_file(&file).unwrap();
        assert_isolated(&restore_newest(&disks.places(), &to).await, &to, "cannot be used");
        fs::write(&file, whole).unwrap();
    }
    restore_newest(&disks.places(), &to).await.unwrap();
    // It is a store now, so nothing is restored over it.
    let before = files(&to);
    let again = restore_newest(&disks.places(), &to).await;
    assert!(matches!(again, Err(BackupError::Store(StoreError::Inconsistent(_)))));
    assert_eq!(files(&to), before);
    Shop::reopen(&to, disks.places());
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_18_old_checkpoints_and_unfinished_ones_are_deleted() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    let folder = disks.at("checkpoints").join(shop.store.store_id().to_string());
    let mut made = Vec::new();
    for round in 0..4 {
        shop.capture(&format!("review {round}"));
        // As if an earlier backup had been stopped before its end.
        let unfinished = folder.join(Uuid::now_v7().to_string());
        fs::create_dir_all(unfinished.join("db")).unwrap();
        fs::write(unfinished.join("db/000001.sst"), "whole").unwrap();
        // This is how a copy looks that was interrupted. Another one had only begun.
        let begun = folder.join(Uuid::now_v7().to_string());
        fs::create_dir_all(&begun).unwrap();
        fs::write(begun.join("FORMAT#1"), "half").unwrap();
        fs::write(unfinished.join("db/000002.sst#1"), "half").unwrap();
        made.push(shop.back_up(2).await.unwrap().id);
    }
    drop(shop);
    let of = |path: &Path| path.strip_prefix(&folder).unwrap().iter().next().unwrap().to_owned();
    let mut left: Vec<_> =
        fs::read_dir(&folder).unwrap().map(|entry| of(&entry.unwrap().path())).collect();
    left.sort_unstable();
    assert_eq!(left, [made[2].to_string().as_str(), made[3].to_string().as_str()]);
    for (at, id) in made.iter().enumerate() {
        let wanted = Wanted { checkpoint: Some(*id), ..Wanted::default() };
        let done = restore(&disks.places(), &disks.at(&format!("new-{at}")), wanted).await;
        assert_eq!(done.is_ok(), at >= 2, "{done:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_20_buckets_work_like_folders_with_their_own_keys() {
    let (disks, bucket) = (Disks::new(), Bucket::default());
    let at = bucket.start().await;
    let places = || {
        let place =
            |name: &str| Some((format!("s3://{name}/shop"), keys(&format!("{name}-key"), &at)));
        let (backup, ledger, mark) = (place("checkpoints"), place("ledger"), place("mark"));
        let places = Places::new(Urls { backup, ledger, mark }, &disks.at("data"));
        std::sync::Arc::new(places.unwrap().unwrap())
    };
    let mut shop = Shop::new(&disks.at("data"), places());
    let (kept, erased) = lose_after_changes(&mut shop).await;
    // An outage changes nothing about what is in effect here.
    bucket.set_down(true);
    shop.put(Action::Promote, false);
    assert!(shop.publisher.publish().await.is_err());
    assert_eq!(shop.store.pending_control().unwrap().changes, 1);
    bucket.set_down(false);
    shop.publisher.publish().await.unwrap();
    // Nobody could see the parts of an upload that failed, so they must not stay.
    bucket.refuse_parts(true);
    assert!(shop.back_up(7).await.is_err());
    assert_eq!(bucket.unfinished(), 0);
    bucket.refuse_parts(false);
    // A mark that is stored although its answer is lost, with another change before the retry.
    shop.put(Action::Promote, false);
    bucket.lose_answer("mark");
    let error = shop.publisher.publish().await.unwrap_err().to_string();
    assert!(error.contains("lost for [hidden]"), "{error}");
    shop.put(Action::Promote, false);
    shop.publisher.publish().await.unwrap();
    assert_eq!(shop.store.pending_control().unwrap().changes, 0);
    drop(shop);
    let done = restore_newest(&places(), &disks.at("new")).await.unwrap();
    assert_eq!(done.changes, 7);
    assert_restored(&disks.at("new"), places(), kept, erased);
    let asked = bucket.asked();
    assert!(asked.iter().all(|(key, bucket)| *key == format!("{bucket}-key")));
    for name in ["checkpoints", "ledger", "mark"] {
        assert!(asked.iter().any(|(_, bucket)| bucket == name));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_06_15_accepting_unmarked_changes_can_be_continued() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    let (kept, erased) = lose_after_changes(&mut shop).await;
    copy_folder(&disks.at("mark"), &disks.at("older-mark"));
    shop.put(Action::Promote, false);
    shop.publisher.publish().await.unwrap();
    drop(shop);
    fs::remove_dir_all(disks.at("mark")).unwrap();
    fs::rename(disks.at("older-mark"), disks.at("mark")).unwrap();
    let marks = disks.marks()[0].parent().unwrap().to_owned();
    let accepted = Wanted { accept_unmarked: true, ..Wanted::default() };
    let to = disks.at("new");
    // The new mark cannot be made, once all is applied.
    fs::set_permissions(&marks, fs::Permissions::from_mode(0o500)).unwrap();
    let stopped = restore(&disks.places(), &to, accepted).await;
    assert_isolated(&stopped, &to, "cannot be used");
    fs::set_permissions(&marks, fs::Permissions::from_mode(0o700)).unwrap();
    assert_isolated(&restore_newest(&disks.places(), &to).await, &to, "1 changes after its mark");
    let other = Wanted { store_id: Some(Uuid::nil()), ..accepted };
    assert_isolated(&restore(&disks.places(), &to, other).await, &to, "another store");
    // The files are all there, so the checkpoint is not needed any more.
    fs::remove_dir_all(disks.at("checkpoints").join(marks.file_name().unwrap())).unwrap();
    let done = restore(&disks.places(), &to, accepted).await.unwrap();
    assert_eq!(done.changes, 5);
    assert_restored(&to, disks.places(), kept, erased);
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_06_11_what_a_refused_copy_left_in_the_ledger_can_be_passed_over() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.back_up(7).await.unwrap();
    drop(shop);
    copy_folder(&disks.at("data"), &disks.at("clone"));
    let mut shop = Shop::reopen(&disks.at("data"), disks.places());
    let mut clone = Shop::reopen(&disks.at("clone"), disks.places());
    clone.publisher.check().await.unwrap();
    shop.put(Action::Promote, false);
    shop.publisher.publish().await.unwrap();
    clone.put(Action::Operate, true);
    clone.put(Action::Operate, true);
    assert!(matches!(clone.publisher.publish().await, Err(BackupError::Replaced)));
    drop((shop, clone));
    let to = disks.at("new");
    assert_isolated(&restore_newest(&disks.places(), &to).await, &to, "1 changes after its mark");
    let accepted = Wanted { accept_unmarked: true, ..Wanted::default() };
    assert_eq!(restore(&disks.places(), &to, accepted).await.unwrap().changes, 1);
    let shop = Shop::reopen(&to, disks.places());
    let may = |action| shop.store.check_access(&shop.caller, &scope(store::SCOPE), action, || NOW);
    may(Action::Promote).unwrap();
    may(Action::Operate).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_13_a_backup_that_fails_leaves_no_copy_and_nobody_else_can_read_one() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.capture("a review");
    shop.back_up(7).await.unwrap();
    let folder = disks.at("checkpoints").join(shop.store.store_id().to_string());
    for folder in [&folder, &disks.at("ledger").join(folder.file_name().unwrap())] {
        if folder.exists() {
            assert_eq!(fs::metadata(folder).unwrap().permissions().mode() & 0o777, 0o700);
        }
    }
    let before = files(&folder);
    fs::rename(disks.at("ledger"), disks.at("away")).unwrap();
    shop.put(Action::Promote, false);
    assert!(shop.back_up(7).await.is_err());
    assert_eq!(files(&folder), before);
    // Also if that happens only after the files were copied.
    fs::rename(disks.at("away"), disks.at("ledger")).unwrap();
    shop.publisher.publish().await.unwrap();
    let late = anvay_backup::back_up(&shop.store, &shop.places, 7, NOW, &mut Late(0)).await;
    assert!(late.is_err());
    assert_eq!(files(&folder), before);
    // One that cannot be read does not keep others from being made.
    let manifest = before.iter().find(|file| file.ends_with("manifest.json")).unwrap();
    fs::write(manifest, "{}").unwrap();
    let store_id = shop.store.store_id();
    assert_eq!(anvay_backup::newest_made_at(&shop.places, store_id).await.unwrap(), None);
    shop.back_up(7).await.unwrap();
    assert_eq!(anvay_backup::newest_made_at(&shop.places, store_id).await.unwrap(), Some(NOW));
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_06_a_part_that_begins_before_the_mark_is_not_left_out() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.back_up(7).await.unwrap();
    copy_folder(&disks.at("mark"), &disks.at("first-marks"));
    let promote = |shop: &Shop| {
        shop.store.check_access(&shop.caller, &scope(store::SCOPE), Action::Promote, || NOW)
    };
    shop.put(Action::Promote, false);
    shop.publisher.publish().await.unwrap();
    copy_folder(&disks.at("mark"), &disks.at("second-marks"));
    let use_marks = |name: &str| {
        fs::remove_dir_all(disks.at("mark")).unwrap();
        copy_folder(&disks.at(name), &disks.at("mark"));
    };
    // As if the answer for the second mark was lost: it stores all since the first, and is
    // lost before it makes another mark.
    use_marks("first-marks");
    shop.put(Action::Promote, true);
    let mut unaware = Publisher::new(std::sync::Arc::clone(&shop.store), disks.places());
    unaware.publish().await.unwrap();
    use_marks("second-marks");
    promote(&shop).unwrap_err();
    drop((shop, unaware));
    let to = disks.at("new");
    assert_isolated(&restore_newest(&disks.places(), &to).await, &to, "1 changes after its mark");
    let accepted = Wanted { accept_unmarked: true, ..Wanted::default() };
    assert_eq!(restore(&disks.places(), &to, accepted).await.unwrap().changes, 2);
    promote(&Shop::reopen(&to, disks.places())).unwrap_err();
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_18_checkpoints_go_on_if_old_ones_cannot_be_deleted() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    let old = shop.back_up(1).await.unwrap().id;
    let store_id = shop.store.store_id();
    let old = disks.at("checkpoints").join(store_id.to_string()).join(old.to_string());
    let count = || fs::read_dir(old.parent().unwrap()).unwrap().count();
    fs::set_permissions(&old, fs::Permissions::from_mode(0o500)).unwrap();
    for _ in 0..2 {
        assert!(shop.back_up(1).await.is_err());
        // The others are deleted all the same.
        assert_eq!(count(), 2);
        let newest = fs::read_dir(old.parent().unwrap()).unwrap();
        let newest = newest.map(|entry| entry.unwrap().path()).max().unwrap();
        assert!(newest != old && newest.join("manifest.json").exists());
    }
    fs::set_permissions(&old, fs::Permissions::from_mode(0o700)).unwrap();
    shop.back_up(1).await.unwrap();
    assert_eq!(count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_06_marks_from_before_another_restore_do_not_undo_what_came_after() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.put(Action::Promote, false);
    shop.back_up(7).await.unwrap();
    drop(shop);
    copy_folder(&disks.at("mark"), &disks.at("older-marks"));
    restore_newest(&disks.places(), &disks.at("second")).await.unwrap();
    let mut second = Shop::reopen(&disks.at("second"), disks.places());
    second.put(Action::Promote, true);
    second.publisher.publish().await.unwrap();
    drop(second);
    fs::remove_dir_all(disks.at("mark")).unwrap();
    copy_folder(&disks.at("older-marks"), &disks.at("mark"));
    let to = disks.at("third");
    assert_isolated(&restore_newest(&disks.places(), &to).await, &to, "1 changes after its mark");
    let accepted = Wanted { accept_unmarked: true, ..Wanted::default() };
    restore(&disks.places(), &to, accepted).await.unwrap();
    let third = Shop::reopen(&to, disks.places());
    let may =
        third.store.check_access(&third.caller, &scope(store::SCOPE), Action::Promote, || NOW);
    may.unwrap_err();
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_21_a_checkpoint_that_was_changed_with_its_manifest_is_refused() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.back_up(7).await.unwrap();
    drop(shop);
    let all = files(&disks.at("checkpoints"));
    let manifest = all.iter().find(|file| file.ends_with("manifest.json")).unwrap();
    // Still a manifest that says the truth about its files.
    let text = fs::read_to_string(manifest).unwrap();
    fs::write(manifest, text.replace("\"server\":\"", "\"server\":\"9")).unwrap();
    let refused = restore_newest(&disks.places(), &disks.at("new")).await.unwrap_err().to_string();
    assert!(refused.contains("cannot be trusted"), "{refused}");
    assert!(!disks.at("new").exists());
}

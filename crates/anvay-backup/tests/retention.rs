//! Which checkpoints stay.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

#[path = "../../anvay-storage/tests/support/mod.rs"]
mod store;
mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anvay_backup::{BackupError, Cover, Publisher, Wanted, back_up, newest_made_at, restore};
use anvay_core::Action;
use store::NOW;
use support::bucket::{Bucket, places};
use support::{Disks, Shop, copy_folder, files, restore_newest};

/// Deletes a file of the copy once all are there, as another server could.
struct Deletes(PathBuf);

impl Cover for Deletes {
    fn cover(&mut self, _: u64) -> impl Future<Output = Result<(), BackupError>> + Send {
        let copied = files(&self.0);
        if let Some(file) = copied.iter().find(|file| file.ends_with("CURRENT")) {
            fs::remove_file(file).unwrap();
        }
        std::future::ready(Ok(()))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_18_a_copy_that_was_deleted_meanwhile_does_not_count() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.publisher.publish().await.unwrap();
    let mut deletes = Deletes(disks.at("checkpoints"));
    let done = back_up(&shop.store, &shop.places, 7, NOW, &mut deletes).await;
    assert!(done.unwrap_err().to_string().contains("gone again"));
    assert_eq!(files(&disks.at("checkpoints")).len(), 0);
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
        assert!(shop.back_up(1).await.unwrap().not_deleted.is_some());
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
async fn v10b_18_a_checkpoint_that_cannot_be_used_pushes_out_no_other() {
    pushes_out_no_other(|folder| fs::write(folder.join("manifest.json"), "{}").unwrap()).await;
    pushes_out_no_other(|folder| fs::remove_file(folder.join("db/CURRENT")).unwrap()).await;
    pushes_out_no_other(|folder| fs::write(folder.join("FORMAT"), "").unwrap()).await;
}

async fn pushes_out_no_other(damage: impl Fn(&Path)) {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    let good = shop.back_up(2).await.unwrap().id;
    let bad = shop.back_up(2).await.unwrap().id;
    let folder = disks.at("checkpoints").join(shop.store.store_id().to_string());
    let there = |id: uuid::Uuid| folder.join(id.to_string()).exists();
    damage(&folder.join(bad.to_string()));
    let third = shop.back_up(2).await.unwrap().id;
    assert!(there(good) && there(bad) && there(third));
    // Once two newer ones can be used, neither of the first two is needed.
    let fourth = shop.back_up(2).await.unwrap().id;
    assert!(!there(good) && !there(bad) && there(third) && there(fourth));
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_18_an_older_mark_covers_no_newer_checkpoint() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.publisher.publish().await.unwrap();
    let before = shop.store.control_head().unwrap().sequence;
    shop.put(Action::Promote, false);
    shop.publisher.publish().await.unwrap();
    let covers = async |number| anvay_backup::covers(&shop.store, &shop.places, number).await;
    assert!(covers(before + 1).await.unwrap());
    // As if the place was itself restored from a backup.
    fs::remove_file(disks.marks().last().unwrap()).unwrap();
    assert!(!shop.store.is_pending(before + 1).unwrap());
    assert!(!covers(before + 1).await.unwrap());
    assert!(covers(before).await.unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_09_a_mark_that_the_store_has_not_noted_covers_no_checkpoint() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.publisher.publish().await.unwrap();
    let head = shop.store.control_head().unwrap().sequence;
    let covers = async || anvay_backup::covers(&shop.store, &shop.places, head).await.unwrap();
    assert!(covers().await);
    // As if it was stopped right after the first mark was made. Started without the places, it
    // would not know that an erasure has to wait.
    shop.store.forget_stored().unwrap();
    assert!(!covers().await);
    let mut publisher = Publisher::new(Arc::clone(&shop.store), disks.places());
    publisher.check().await.unwrap();
    assert!(covers().await);
}

/// Is replaced by another server once the checkpoint is complete.
struct Replaced(PathBuf);

impl Cover for Replaced {
    fn cover(&mut self, _: u64) -> impl Future<Output = Result<(), BackupError>> + Send {
        let made = files(&self.0).iter().filter(|file| file.ends_with("manifest.json")).count();
        std::future::ready(if made < 2 { Ok(()) } else { Err(BackupError::Replaced) })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_18_a_server_that_is_replaced_at_the_end_deletes_only_its_own() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.back_up(1).await.unwrap();
    let before = files(&disks.at("checkpoints"));
    let mut replaced = Replaced(disks.at("checkpoints"));
    let done = back_up(&shop.store, &shop.places, 1, NOW, &mut replaced).await;
    assert!(matches!(done, Err(BackupError::Replaced)));
    assert_eq!(files(&disks.at("checkpoints")), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_18_looking_for_marks_lists_nothing_of_the_checkpoints() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.back_up(1).await.unwrap();
    let of_checkpoints =
        disks.at("mark").join(shop.store.store_id().to_string()).join("checkpoints");
    // Listing it would fail, and it grows with each checkpoint.
    fs::set_permissions(&of_checkpoints, fs::Permissions::from_mode(0o000)).unwrap();
    let checked = shop.publisher.check().await;
    shop.put(Action::Promote, false);
    let published = shop.publisher.publish().await;
    fs::set_permissions(&of_checkpoints, fs::Permissions::from_mode(0o700)).unwrap();
    checked.unwrap();
    published.unwrap();
}

/// Another server takes over right after the last look before the checkpoint is complete, and
/// then the mark cannot be reached.
struct TakenOver<'a> {
    disks: &'a Disks,
    looks: usize,
}

impl Cover for TakenOver<'_> {
    async fn cover(&mut self, _: u64) -> Result<(), BackupError> {
        self.looks += 1;
        if self.looks == 2 {
            restore_newest(&self.disks.places(), &self.disks.at("second")).await?;
            let mut second = Shop::reopen(&self.disks.at("second"), self.disks.places());
            second.put(Action::Promote, true);
            second.publisher.publish().await?;
        }
        let outage = || BackupError::NoCheckpoint("the mark cannot be reached".to_owned());
        if self.looks < 3 { Ok(()) } else { Err(outage()) }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_18_the_last_checkpoint_of_a_replaced_server_takes_nothing_back() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.put(Action::Promote, false);
    let first = shop.back_up(1).await.unwrap();
    let mut taken_over = TakenOver { disks: &disks, looks: 0 };
    back_up(&shop.store, &shop.places, 1, NOW, &mut taken_over).await.unwrap_err();
    drop(shop);
    // It is there, and has only what came before. The ledger of the new server applies to it.
    let to = disks.at("third");
    let third = restore_newest(&disks.places(), &to).await.unwrap();
    assert!(third.checkpoint > first.id);
    let mut third = Shop::reopen(&to, disks.places());
    let scope = store::facts::scope(store::SCOPE);
    let may = third.store.check_access(&third.caller, &scope, Action::Promote, || NOW);
    may.unwrap_err();
    // It pushes out none of the new server, whose checkpoints all count as newer.
    let newer = third.back_up(1).await.unwrap();
    let left = restore_newest(&disks.places(), &disks.at("fourth")).await.unwrap();
    assert_eq!(left.checkpoint, newer.id);
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_18_a_checkpoint_that_is_completed_during_a_look_stays() {
    let disks = Disks::new();
    let bucket = Bucket::new(disks.at("data").parent().unwrap());
    let running = bucket.start();
    let places = places(&running.address, &disks.at("data"));
    let mut shop = Shop::new(&disks.at("data"), Arc::clone(&places));
    let first = shop.back_up(7).await.unwrap();
    // As if a server on a copy of the same disk had completed it only now.
    bucket.leave_out("manifest.json");
    shop.back_up(7).await.unwrap();
    let wanted = Wanted { checkpoint: Some(first.id), ..Wanted::default() };
    let restored = restore(&places, &disks.at("new"), wanted).await.unwrap();
    assert_eq!(restored.checkpoint, first.id);
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_11_a_server_is_told_that_it_was_replaced_also_if_it_cannot_delete() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.back_up(1).await.unwrap();
    let mut replaced = ReplacedAndRefused(disks.at("checkpoints"));
    let done = back_up(&shop.store, &shop.places, 1, NOW, &mut replaced).await;
    let folders = files(&disks.at("checkpoints"));
    for file in &folders {
        fs::set_permissions(file.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
    }
    assert!(matches!(done, Err(BackupError::Replaced)));
    assert_eq!(folders.iter().filter(|file| file.ends_with("manifest.json")).count(), 2);
}

/// Is replaced once the checkpoint is complete, and may not delete it.
struct ReplacedAndRefused(PathBuf);

impl Cover for ReplacedAndRefused {
    async fn cover(&mut self, sequence: u64) -> Result<(), BackupError> {
        let manifests = files(&self.0).into_iter().filter(|file| file.ends_with("manifest.json"));
        for manifest in manifests.skip(1) {
            let folder = manifest.parent().unwrap();
            fs::set_permissions(folder, fs::Permissions::from_mode(0o500)).unwrap();
        }
        Replaced(self.0.clone()).cover(sequence).await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_18_a_checkpoint_of_another_copy_pushes_out_no_other() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    let good = shop.back_up(7).await.unwrap().id;
    drop(shop);
    copy_folder(&disks.at("data"), &disks.at("clone"));
    let mut shop = Shop::reopen(&disks.at("data"), disks.places());
    shop.put(Action::Promote, false);
    let other = shop.back_up(7).await.unwrap().id;
    drop(shop);
    // The mark is set back, and the copy goes on with a change of its own.
    fs::remove_file(disks.marks().into_iter().max().unwrap()).unwrap();
    let mut clone = Shop::reopen(&disks.at("clone"), disks.places());
    clone.put(Action::Operate, false);
    let folder = disks.at("checkpoints").join(clone.store.store_id().to_string());
    // Nor does it count as the newest, or the next one would come late.
    let newest_of_clone = async || newest_made_at(&clone.store, &clone.places).await.unwrap();
    assert_eq!(newest_of_clone().await, Some(NOW));
    fs::rename(folder.join(good.to_string()), disks.at("good")).unwrap();
    assert_eq!(newest_of_clone().await, None);
    fs::rename(disks.at("good"), folder.join(good.to_string())).unwrap();
    let newest = clone.back_up(2).await.unwrap().id;
    let there = |id: uuid::Uuid| folder.join(id.to_string()).exists();
    assert!(there(good) && there(other) && there(newest));
    // One that can be restored replaces both.
    clone.back_up(2).await.unwrap();
    assert!(!there(good) && !there(other) && there(newest));
}

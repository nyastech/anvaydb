//! Which checkpoints stay.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

#[path = "../../anvay-storage/tests/support/mod.rs"]
mod store;
mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use support::{Disks, Shop};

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

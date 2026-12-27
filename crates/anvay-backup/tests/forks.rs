//! A ledger that goes on in two ways.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

#[path = "../../anvay-storage/tests/support/mod.rs"]
mod store;
mod support;

use std::fs;
use std::sync::Arc;

use anvay_backup::{Publisher, Wanted, restore};
use anvay_core::Action;
use support::{Disks, Shop, assert_isolated, copy_folder, files};

#[tokio::test(flavor = "multi_thread")]
async fn v10b_06_a_fork_inside_a_longer_part_is_noticed() {
    let disks = Disks::new();
    let use_marks = |name: &str| {
        fs::remove_dir_all(disks.at("mark")).unwrap();
        copy_folder(&disks.at(name), &disks.at("mark"));
    };
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.back_up(7).await.unwrap();
    copy_folder(&disks.at("mark"), &disks.at("first-marks"));
    // One part with two changes, which both copies of the store have.
    shop.put(Action::Promote, false);
    shop.put(Action::Promote, true);
    shop.publisher.publish().await.unwrap();
    copy_folder(&disks.at("mark"), &disks.at("second-marks"));
    drop(shop);
    copy_folder(&disks.at("data"), &disks.at("clone"));
    // The clone adds a third in a part of its own.
    let mut clone = Shop::reopen(&disks.at("clone"), disks.places());
    clone.put(Action::Promote, false);
    clone.publisher.publish().await.unwrap();
    // The other one adds another third, in one part with the first two.
    use_marks("first-marks");
    let shop = Shop::reopen(&disks.at("data"), disks.places());
    shop.put(Action::Operate, true);
    Publisher::new(Arc::clone(&shop.store), disks.places()).publish().await.unwrap();
    drop((shop, clone));
    use_marks("first-marks");
    let accepted = Wanted { accept_unmarked: true, ..Wanted::default() };
    let to = disks.at("new");
    assert_isolated(&restore(&disks.places(), &to, accepted).await, &to, "in two ways");
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_06_a_damaged_part_after_the_mark_is_not_passed_over() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.put(Action::Promote, false);
    shop.back_up(7).await.unwrap();
    copy_folder(&disks.at("mark"), &disks.at("older-marks"));
    shop.put(Action::Promote, true);
    shop.publisher.publish().await.unwrap();
    drop(shop);
    fs::remove_dir_all(disks.at("mark")).unwrap();
    copy_folder(&disks.at("older-marks"), &disks.at("mark"));
    let part = files(&disks.at("ledger")).pop().unwrap();
    let whole = fs::read(&part).unwrap();
    fs::write(&part, &whole[..whole.len() / 2]).unwrap();
    let accepted = Wanted { accept_unmarked: true, ..Wanted::default() };
    let to = disks.at("new");
    assert_isolated(&restore(&disks.places(), &to, accepted).await, &to, "a damaged part");
    fs::write(&part, whole).unwrap();
    assert_eq!(restore(&disks.places(), &to, accepted).await.unwrap().changes, 1);
}

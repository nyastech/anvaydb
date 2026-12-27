//! What only a place that is a folder has to do, and the settings. See `verification/V10b/cases.md`.
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
// One of them is a list of settings.
#![allow(clippy::too_many_lines)]

#[path = "../../anvay-storage/tests/support/mod.rs"]
mod store;
mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

use anvay_backup::{Keys, Places, Publisher, SettingsError, Urls};
use anvay_core::Action;
use support::bucket::keys;
use support::{Disks, Shop, files};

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
        (a, b, "file://ROOT/missing/../link/mark"),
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

#[tokio::test(flavor = "multi_thread")]
async fn v10b_09_what_may_not_survive_a_power_loss_is_not_stored() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.publisher.publish().await.unwrap();
    shop.put(Action::Promote, false);
    shop.publisher.publish().await.unwrap();
    let before = files(&disks.at("ledger")).len();
    shop.put(Action::Promote, true);
    let folder = disks.at("ledger").join(shop.store.store_id().to_string());
    let allow = |mode| fs::set_permissions(&folder, fs::Permissions::from_mode(mode)).unwrap();
    // Files can be made in it, but it cannot be synced.
    allow(0o300);
    for _ in 0..2 {
        shop.publisher.publish().await.unwrap_err();
        assert_eq!(shop.store.pending_control().unwrap().changes, 1);
    }
    allow(0o700);
    assert_eq!(files(&disks.at("ledger")).len(), before + 1);
    shop.publisher.publish().await.unwrap();
    assert_eq!(shop.store.pending_control().unwrap().changes, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_18_a_folder_that_others_can_read_is_closed_to_them() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    let store_id = shop.store.store_id().to_string();
    let folders = ["checkpoints", "ledger", "mark"].map(|name| disks.at(name).join(&store_id));
    for folder in &folders {
        fs::create_dir(folder).unwrap();
        fs::set_permissions(folder, fs::Permissions::from_mode(0o755)).unwrap();
    }
    shop.back_up(1).await.unwrap();
    for folder in folders {
        assert_eq!(fs::metadata(folder).unwrap().permissions().mode() & 0o777, 0o700);
    }
}

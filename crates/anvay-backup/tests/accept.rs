//! Accepting what a restore was refused for. See `verification/V10b/cases.md`.
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

#[path = "../../anvay-storage/tests/support/mod.rs"]
mod store;
mod support;

use std::fs;

use anvay_backup::{BackupError, Code, Restored, Wanted, restore};
use anvay_core::Action;
use support::{Disks, Shop, assert_isolated, copy_folder, restore_newest};

fn code(refused: &Result<Restored, BackupError>) -> Code {
    let Err(BackupError::Unmarked { code, .. }) = refused else { panic!("{refused:?}") };
    *code
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_06_only_what_was_named_is_accepted() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.back_up(7).await.unwrap();
    copy_folder(&disks.at("mark"), &disks.at("older-marks"));
    let to = disks.at("new");
    let mut codes = Vec::new();
    for promote in [true, false] {
        shop.put(Action::Promote, promote);
        shop.publisher.publish().await.unwrap();
        fs::rename(disks.at("mark"), disks.at("right-marks")).unwrap();
        copy_folder(&disks.at("older-marks"), &disks.at("mark"));
        let accepted = Wanted { accept_unmarked: codes.last().copied(), ..Wanted::default() };
        // The code of the first time does not fit what came after it.
        let refused = restore(&disks.places(), &to, accepted).await;
        assert_isolated(&refused, &to, "changes after its mark");
        codes.push(code(&refused));
        fs::remove_dir_all(disks.at("mark")).unwrap();
        fs::rename(disks.at("right-marks"), disks.at("mark")).unwrap();
    }
    assert_ne!(codes[0], codes[1]);
    drop(shop);
    fs::remove_dir_all(disks.at("mark")).unwrap();
    fs::rename(disks.at("older-marks"), disks.at("mark")).unwrap();
    // It is the same each time, also as text.
    assert_eq!(code(&restore_newest(&disks.places(), &to).await), codes[1]);
    let typed = codes[1].to_string().parse().unwrap();
    assert!("12".parse::<Code>().is_err());
    let accepted = Wanted { accept_unmarked: Some(typed), ..Wanted::default() };
    assert_eq!(restore(&disks.places(), &to, accepted).await.unwrap().changes, 2);
}

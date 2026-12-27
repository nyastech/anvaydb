//! A ledger that goes on in two ways.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

#[path = "../../anvay-storage/tests/support/mod.rs"]
mod store;
mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;

use anvay_backup::{BackupError, Publisher, Wanted, Watch, restore};
use anvay_core::Action;
use support::{ACTOR, Disks, Shop, assert_isolated, copy_folder, files, restore_newest};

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

#[tokio::test(flavor = "multi_thread")]
async fn v10b_06_a_damaged_part_matters_unless_others_have_all_of_it() {
    let disks = Disks::new();
    let use_marks = |name: &str| {
        fs::remove_dir_all(disks.at("mark")).unwrap();
        copy_folder(&disks.at(name), &disks.at("mark"));
    };
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.back_up(7).await.unwrap();
    copy_folder(&disks.at("mark"), &disks.at("older-marks"));
    let before = files(&disks.at("ledger"));
    drop(shop);
    copy_folder(&disks.at("data"), &disks.at("clone"));
    let mut clone = Shop::reopen(&disks.at("clone"), disks.places());
    clone.put(Action::Operate, true);
    clone.publisher.publish().await.unwrap();
    let mut parts = files(&disks.at("ledger"));
    parts.retain(|part| !before.contains(part));
    let of_clone = parts.pop().unwrap();
    let whole = fs::read(&of_clone).unwrap();
    fs::write(&of_clone, "damaged").unwrap();
    // The other copy goes on for longer, and all of its parts are whole.
    use_marks("older-marks");
    let mut shop = Shop::reopen(&disks.at("data"), disks.places());
    for revoked in [false, true] {
        shop.put(Action::Promote, revoked);
        shop.publisher.publish().await.unwrap();
    }
    drop((shop, clone));
    use_marks("older-marks");
    let accepted = Wanted { accept_unmarked: true, ..Wanted::default() };
    let to = disks.at("new");
    assert_isolated(&restore(&disks.places(), &to, accepted).await, &to, "a damaged part");
    fs::write(&of_clone, whole).unwrap();
    assert_isolated(&restore(&disks.places(), &to, accepted).await, &to, "in two ways");
    fs::remove_file(&of_clone).unwrap();
    assert_eq!(restore(&disks.places(), &to, accepted).await.unwrap().changes, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_06_a_missing_part_after_the_mark_is_not_passed_over() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.back_up(7).await.unwrap();
    copy_folder(&disks.at("mark"), &disks.at("older-marks"));
    let before = files(&disks.at("ledger"));
    for revoked in [false, false, true] {
        shop.put(Action::Promote, revoked);
        shop.publisher.publish().await.unwrap();
    }
    drop(shop);
    fs::remove_dir_all(disks.at("mark")).unwrap();
    copy_folder(&disks.at("older-marks"), &disks.at("mark"));
    let mut parts = files(&disks.at("ledger"));
    parts.retain(|part| !before.contains(part));
    let accepted = Wanted { accept_unmarked: true, ..Wanted::default() };
    let to = disks.at("new");
    // Right after the mark, and further on.
    for missing in &parts[..2] {
        let whole = fs::read(missing).unwrap();
        fs::remove_file(missing).unwrap();
        assert_isolated(&restore(&disks.places(), &to, accepted).await, &to, "a gap");
        fs::write(missing, whole).unwrap();
    }
    assert_eq!(restore(&disks.places(), &to, accepted).await.unwrap().changes, 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_11_what_a_replaced_server_still_adds_does_not_count() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.back_up(7).await.unwrap();
    copy_folder(&disks.at("mark"), &disks.at("older-marks"));
    restore_newest(&disks.places(), &disks.at("second")).await.unwrap();
    // As if the old server had looked right before the new one took over.
    fs::rename(disks.at("mark"), disks.at("right-marks")).unwrap();
    fs::rename(disks.at("older-marks"), disks.at("mark")).unwrap();
    let before = files(&disks.at("ledger")).len();
    shop.put(Action::Promote, false);
    shop.publisher.publish().await.unwrap();
    assert_eq!(files(&disks.at("ledger")).len(), before + 1);
    drop(shop);
    fs::remove_dir_all(disks.at("mark")).unwrap();
    fs::rename(disks.at("right-marks"), disks.at("mark")).unwrap();
    // An earlier mark tells that it was replaced, so nobody has to accept anything.
    let done = restore_newest(&disks.places(), &disks.at("third")).await.unwrap();
    assert_eq!(done.changes, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_11_a_new_server_is_noticed_also_if_the_marks_were_set_back() {
    // How many marks were lost, of which the restore makes one again.
    for lost in 1..=3 {
        let disks = Disks::new();
        let mut shop = Shop::new(&disks.at("data"), disks.places());
        shop.back_up(7).await.unwrap();
        for revoked in [false, true, false] {
            shop.put(Action::Promote, revoked);
            shop.publisher.publish().await.unwrap();
        }
        let mut watch = Watch::new(Arc::clone(&shop.store), disks.places());
        watch.check().await.unwrap();
        let marks = disks.marks();
        for mark in &marks[marks.len() - lost..] {
            fs::remove_file(mark).unwrap();
        }
        // Marks that are only missing are no other server.
        let missing = watch.check().await.unwrap_err();
        assert!(missing.to_string().contains("is missing"), "{missing}");
        let accepted = Wanted { accept_unmarked: true, ..Wanted::default() };
        restore(&disks.places(), &disks.at("new"), accepted).await.unwrap();
        assert!(matches!(watch.check().await, Err(BackupError::Replaced)));
        assert!(matches!(shop.publisher.check().await, Err(BackupError::Replaced)));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_06_a_damaged_part_does_not_matter_if_others_have_all_of_it() {
    let disks = Disks::new();
    let use_marks = |name: &str| {
        fs::remove_dir_all(disks.at("mark")).unwrap();
        copy_folder(&disks.at(name), &disks.at("mark"));
    };
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.back_up(7).await.unwrap();
    copy_folder(&disks.at("mark"), &disks.at("older-marks"));
    let before = files(&disks.at("ledger"));
    shop.put(Action::Promote, false);
    shop.publisher.publish().await.unwrap();
    let mut parts = files(&disks.at("ledger"));
    parts.retain(|part| !before.contains(part));
    // One that did not know of this stores it again, with the next change.
    use_marks("older-marks");
    shop.put(Action::Promote, true);
    let mut unaware = Publisher::new(Arc::clone(&shop.store), disks.places());
    unaware.publish().await.unwrap();
    use_marks("older-marks");
    drop((shop, unaware));
    fs::write(&parts[0], "damaged").unwrap();
    let accepted = Wanted { accept_unmarked: true, ..Wanted::default() };
    let done = restore(&disks.places(), &disks.at("new"), accepted).await.unwrap();
    assert_eq!(done.changes, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_06_marks_that_were_set_back_hide_no_newer_server() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.put(Action::Promote, false);
    shop.back_up(7).await.unwrap();
    copy_folder(&disks.at("mark"), &disks.at("older-marks"));
    restore_newest(&disks.places(), &disks.at("second")).await.unwrap();
    let mut second = Shop::reopen(&disks.at("second"), disks.places());
    second.put(Action::Promote, true);
    second.publisher.publish().await.unwrap();
    drop(second);
    // The old server goes on from its own mark, with as many changes.
    fs::remove_dir_all(disks.at("mark")).unwrap();
    copy_folder(&disks.at("older-marks"), &disks.at("mark"));
    shop.put(Action::Operate, false);
    shop.publisher.publish().await.unwrap();
    let to = disks.at("third");
    for _ in 0..2 {
        let restored = restore_newest(&disks.places(), &to).await;
        assert_isolated(&restored, &to, "of a server that no mark knows");
    }
    // Nor if there is a checkpoint after all of that.
    shop.back_up(7).await.unwrap();
    drop(shop);
    let after = disks.at("fourth");
    let restored = restore_newest(&disks.places(), &after).await;
    assert_isolated(&restored, &after, "of a server that no mark knows");
    let accepted = Wanted { accept_unmarked: true, ..Wanted::default() };
    assert_eq!(restore(&disks.places(), &to, accepted).await.unwrap().changes, 1);
}

/// A server makes three changes. Then the marks are set back, and one on a copy of its disk
/// makes two others. Returns the parts of the first, whose marks are in `right-marks`.
async fn two_copies(disks: &Disks) -> Vec<PathBuf> {
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.put(Action::Promote, false);
    shop.back_up(7).await.unwrap();
    drop(shop);
    copy_folder(&disks.at("data"), &disks.at("clone"));
    copy_folder(&disks.at("mark"), &disks.at("older-marks"));
    let shared = files(&disks.at("ledger"));
    let mut shop = Shop::reopen(&disks.at("data"), disks.places());
    for revoked in [false, true, false] {
        shop.put(Action::Promote, revoked);
        shop.publisher.publish().await.unwrap();
    }
    let mut lost = files(&disks.at("ledger"));
    lost.retain(|part| !shared.contains(part));
    fs::rename(disks.at("mark"), disks.at("right-marks")).unwrap();
    fs::rename(disks.at("older-marks"), disks.at("mark")).unwrap();
    let mut clone = Shop::reopen(&disks.at("clone"), disks.places());
    for revoked in [false, true] {
        clone.put(Action::Operate, revoked);
        clone.publisher.publish().await.unwrap();
    }
    lost
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_06_marks_that_were_set_back_hide_no_copy_of_the_same_disk() {
    let disks = Disks::new();
    let lost = two_copies(&disks).await;
    let to = disks.at("new");
    let newest = disks.marks().into_iter().max().unwrap();
    // The copy can also have been lost before it made its last mark.
    for ahead in [true, false] {
        if ahead {
            fs::rename(&newest, disks.at("newest")).unwrap();
        } else {
            fs::rename(disks.at("newest"), &newest).unwrap();
        }
        let restored = restore_newest(&disks.places(), &to).await;
        assert_isolated(&restored, &to, "of another copy of the same disk");
        let why = restored.unwrap_err().to_string();
        assert_eq!(why.contains("1 changes after its mark"), ahead, "{why}");
        let is_named = |part: &&PathBuf| why.contains(part.file_name().unwrap().to_str().unwrap());
        assert_eq!((lost.len(), lost.iter().filter(is_named).count()), (3, 3), "{why}");
    }
    let accepted = Wanted { accept_unmarked: true, ..Wanted::default() };
    assert_eq!(restore(&disks.places(), &to, accepted).await.unwrap().changes, 2);
    // That is known from then on.
    restore_newest(&disks.places(), &disks.at("later")).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_06_after_a_refusal_the_right_marks_can_be_put_back() {
    let disks = Disks::new();
    two_copies(&disks).await;
    let to = disks.at("new");
    let restored = restore_newest(&disks.places(), &to).await;
    assert_isolated(&restored, &to, "of another copy of the same disk");
    fs::remove_dir_all(disks.at("mark")).unwrap();
    fs::rename(disks.at("right-marks"), disks.at("mark")).unwrap();
    // This leaves out the changes of the copy.
    let accepted = Wanted { accept_unmarked: true, ..Wanted::default() };
    assert_eq!(restore(&disks.places(), &to, accepted).await.unwrap().changes, 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_05_the_checkpoint_of_another_copy_does_not_fit_inside_a_part_either() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.back_up(7).await.unwrap();
    drop(shop);
    copy_folder(&disks.at("data"), &disks.at("clone"));
    let mut shop = Shop::reopen(&disks.at("data"), disks.places());
    shop.put(Action::Promote, false);
    shop.back_up(7).await.unwrap();
    drop(shop);
    fs::remove_file(disks.marks().into_iter().max().unwrap()).unwrap();
    // The end of the checkpoint is in the middle of this part.
    let mut clone = Shop::reopen(&disks.at("clone"), disks.places());
    clone.put(Action::Operate, false);
    clone.put(Action::Operate, true);
    clone.publisher.publish().await.unwrap();
    drop(clone);
    let to = disks.at("new");
    let restored = restore_newest(&disks.places(), &to).await;
    assert_isolated(&restored, &to, "the ledger is not the one of this checkpoint");
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_05_another_way_through_the_ledger_is_found() {
    let disks = Disks::new();
    let use_marks = |name: &str| {
        fs::remove_dir_all(disks.at("mark")).unwrap();
        copy_folder(&disks.at(name), &disks.at("mark"));
    };
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.back_up(7).await.unwrap();
    let before = files(&disks.at("ledger"));
    copy_folder(&disks.at("mark"), &disks.at("marks-at-0"));
    let publish = async |shop: &Shop| {
        let mut unaware = Publisher::new(Arc::clone(&shop.store), disks.places());
        unaware.publish().await.unwrap();
    };
    for _ in 1..=3 {
        shop.put(Action::Promote, false);
    }
    publish(&shop).await;
    copy_folder(&disks.at("mark"), &disks.at("marks-at-3"));
    let mut first = files(&disks.at("ledger"));
    first.retain(|part| !before.contains(part));
    // Each time as if the mark of the one before had not been seen: 1 to 4, 4 to 5, and 5.
    shop.put(Action::Promote, false);
    use_marks("marks-at-0");
    publish(&shop).await;
    copy_folder(&disks.at("mark"), &disks.at("marks-at-4"));
    shop.put(Action::Promote, true);
    for marks in ["marks-at-3", "marks-at-4"] {
        use_marks(marks);
        publish(&shop).await;
    }
    assert_eq!(files(&disks.at("ledger")).len(), before.len() + 4);
    // Without 1 to 3, the part from 4 to 5 leads nowhere.
    fs::remove_file(&first[0]).unwrap();
    let done = restore_newest(&disks.places(), &disks.at("new")).await.unwrap();
    assert_eq!(done.changes, 5);
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_05_parts_that_overlap_make_up_for_a_lost_one() {
    let disks = Disks::new();
    let use_marks = |name: &str| {
        fs::remove_dir_all(disks.at("mark")).unwrap();
        copy_folder(&disks.at(name), &disks.at("mark"));
    };
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.back_up(7).await.unwrap();
    copy_folder(&disks.at("mark"), &disks.at("marks-at-0"));
    let publish = async |shop: &Shop| {
        let before = files(&disks.at("ledger"));
        let mut unaware = Publisher::new(Arc::clone(&shop.store), disks.places());
        unaware.publish().await.unwrap();
        let mut made = files(&disks.at("ledger"));
        made.retain(|part| !before.contains(part));
        made.pop().unwrap()
    };
    // 1, then 1 to 2, and 2 to 3, as if some marks had not been seen.
    shop.put(Action::Promote, false);
    let first = publish(&shop).await;
    copy_folder(&disks.at("mark"), &disks.at("marks-at-1"));
    use_marks("marks-at-0");
    shop.put(Action::Operate, true);
    let both = publish(&shop).await;
    use_marks("marks-at-1");
    shop.put(Action::Promote, true);
    publish(&shop).await;
    drop(shop);
    fs::remove_file(first).unwrap();
    let done = restore_newest(&disks.places(), &disks.at("new")).await.unwrap();
    assert_eq!(done.changes, 3);
    // Without that one too, nothing has the first change.
    fs::remove_file(both).unwrap();
    let to = disks.at("newer");
    assert_isolated(&restore_newest(&disks.places(), &to).await, &to, "no intact entries");
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_06_a_ledger_that_was_cut_in_a_write_is_not_accepted() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.back_up(7).await.unwrap();
    copy_folder(&disks.at("mark"), &disks.at("older-marks"));
    let before = shop.store.control_head().unwrap().sequence;
    let grants = [Action::Promote, Action::Operate].map(|action| {
        let mut grant = store::grant(ACTOR, store::SCOPE, action);
        grant.revoked = true;
        grant
    });
    let actor = anvay_core::Principal::parse(ACTOR).unwrap();
    shop.store.provision(shop.caller.tenant(), &actor, "token-three", &grants).unwrap();
    shop.publisher.publish().await.unwrap();
    let entries = shop.store.control_after(before, usize::MAX).unwrap();
    drop(shop);
    fs::remove_dir_all(disks.at("mark")).unwrap();
    copy_folder(&disks.at("older-marks"), &disks.at("mark"));
    // As whoever can write there could do it, with a name that fits.
    let part = files(&disks.at("ledger")).pop().unwrap();
    let kept = &entries[..entries.len() - 1];
    let end = kept.last().unwrap().head();
    let name = part.file_name().unwrap().to_str().unwrap().to_owned();
    let (first, writer) = (name.split('-').next().unwrap(), name.rsplit('-').next().unwrap());
    let name = format!("{first}-{:020}-{}-{writer}", end.sequence, end.hash);
    let text: String = kept.iter().map(|entry| entry.json.clone() + "\n").collect();
    fs::write(part.with_file_name(name), text).unwrap();
    let whole = fs::read(&part).unwrap();
    fs::remove_file(&part).unwrap();
    let accepted = Wanted { accept_unmarked: true, ..Wanted::default() };
    let to = disks.at("new");
    let cut = restore(&disks.places(), &to, accepted).await;
    assert_isolated(&cut, &to, "in the middle of a write");
    fs::write(&part, whole).unwrap();
    let done = restore(&disks.places(), &to, accepted).await.unwrap();
    assert_eq!(done.changes, entries.len() as u64);
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_09_a_part_lost_while_no_mark_can_be_made_is_stored_again() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.back_up(7).await.unwrap();
    let before = files(&disks.at("ledger"));
    shop.put(Action::Promote, false);
    shop.publisher.publish().await.unwrap();
    let mut parts = files(&disks.at("ledger"));
    parts.retain(|part| !before.contains(part));
    let marks = disks.marks()[0].parent().unwrap().to_owned();
    let allow = |mode| fs::set_permissions(&marks, fs::Permissions::from_mode(mode)).unwrap();
    allow(0o500);
    shop.put(Action::Promote, true);
    shop.publisher.publish().await.unwrap_err();
    // The new part is there, but not its mark.
    assert_eq!(files(&disks.at("ledger")).len(), before.len() + 2);
    fs::remove_file(&parts[0]).unwrap();
    allow(0o700);
    shop.publisher.publish().await.unwrap();
    drop(shop);
    let restored = restore_newest(&disks.places(), &disks.at("new")).await.unwrap();
    assert_eq!(restored.changes, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn v10b_09_a_part_lost_after_a_lost_answer_is_stored_again() {
    let disks = Disks::new();
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    shop.back_up(7).await.unwrap();
    shop.put(Action::Promote, false);
    shop.publisher.publish().await.unwrap();
    let before = files(&disks.at("ledger"));
    shop.put(Action::Promote, true);
    // The mark is made, but this publisher is not told.
    Publisher::new(Arc::clone(&shop.store), disks.places()).publish().await.unwrap();
    let mut parts = files(&disks.at("ledger"));
    parts.retain(|part| !before.contains(part));
    fs::remove_file(&parts[0]).unwrap();
    shop.put(Action::Promote, false);
    shop.publisher.publish().await.unwrap();
    drop(shop);
    let restored = restore_newest(&disks.places(), &disks.at("new")).await.unwrap();
    assert_eq!(restored.changes, 3);
}

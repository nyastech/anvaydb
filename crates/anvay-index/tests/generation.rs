#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::path::Path;

use anvay_core::{ScopePath, Timestamp};
use anvay_index::{Document, Generation, Layer, Positions, Update};
use tempfile::{TempDir, tempdir};
use uuid::Uuid;

const TENANT: Uuid = Uuid::from_u128(1);
const OTHER: Uuid = Uuid::from_u128(2);

struct Event {
    tenant: Uuid,
    scope: ScopePath,
    id: Uuid,
    revision: u64,
    observed_at: i64,
    text: Option<String>,
}

fn text(id: u128, text: &str) -> Event {
    let scope = ScopePath::parse("org:demo/ws:a").unwrap();
    let (id, text) = (Uuid::from_u128(id), Some(text.to_owned()));
    Event { tenant: TENANT, scope, id, revision: 1, observed_at: 0, text }
}

fn apply(index: &Generation, texts: &[Event], position: u64) {
    let updates: Vec<Update> = texts
        .iter()
        .map(|text| Update {
            tenant: text.tenant,
            event_id: text.id,
            document: text.text.as_deref().map(|words| Document {
                layer: Layer::Events,
                scope: &text.scope,
                revision: text.revision,
                observed_at: Timestamp::from_micros(text.observed_at),
                text: words,
            }),
        })
        .collect();
    index.apply(&updates, &Positions::from([(TENANT, position)])).unwrap();
}

fn index(texts: &[Event]) -> (TempDir, Generation) {
    let dir = tempdir().unwrap();
    let index = Generation::create(dir.path()).unwrap();
    apply(&index, texts, 1);
    (dir, index)
}

fn find(index: &Generation, query: &str) -> Vec<u128> {
    let scope = ScopePath::parse("org:demo/ws:a").unwrap();
    let hits = index.search(TENANT, &scope, query, 100).unwrap();
    hits.iter().map(|hit| hit.event_id.as_u128()).collect()
}

#[test]
fn v05a_01_ids_punctuation_english_and_hindi_are_found_as_plain_words() {
    let (_dir, index) = index(&[
        text(1, "Rejected atlas.example because it is a directory listing."),
        text(2, "अस्वीकृत: यह निर्देशिका सूची है।"),
        text(3, "Ticket 0197a3f2-5a4e-7c11-8f00-1234567890ab (review-001)"),
        text(4, "C++ and AND OR NOT title:x"),
    ]);
    for (query, expected) in [
        ("atlas.example", 1),
        ("ATLAS", 1),
        ("निर्देशिका", 2),
        ("0197a3f2-5a4e-7c11-8f00-1234567890ab", 3),
        ("review-001", 3),
        ("title:x", 4),
    ] {
        assert_eq!(find(&index, query), [expected], "{query}");
    }
    // Nothing in a query is an operator, and none of it can fail.
    for query in ["scope:org", "*", "\"", "atla*", "(", "", "-atlas^9999999 zzz~"] {
        let found = find(&index, query);
        assert!(found.is_empty() || found == [1], "{query}: {found:?}");
    }
    let mut found = find(&index, "NOT atlas");
    found.sort_unstable();
    assert_eq!(found, [1, 4]);
}

#[test]
fn v05a_12_word_forms_are_found_after_the_word_as_written() {
    let (_dir, index) = index(&[
        text(1, "They rejected the lead"),
        text(2, "We reject the lead"),
        text(3, "Rejecting the lead"),
        text(4, "यह सूची है"),
        text(5, "यह सूचियाँ हैं"),
    ]);
    assert_eq!(find(&index, "reject"), [2, 3, 1]);
    assert_eq!(find(&index, "rejected")[0], 1);
    assert_eq!(find(&index, "rejected").len(), 3);
    assert_eq!(find(&index, "सूची"), [4]);
}

#[test]
fn better_then_newer_then_higher_ids_come_first() {
    let at = |id, words: &str, observed_at| Event { observed_at, ..text(id, words) };
    let (_dir, index) = index(&[
        at(1, "directory listing", 5),
        at(2, "directory", 9),
        at(3, "directory", 7),
        at(5, "directory", 7),
        at(4, "directory", 7),
        at(6, "unrelated", 99),
    ]);
    assert_eq!(find(&index, "directory listing"), [1, 2, 5, 4, 3]);
}

#[test]
fn other_scopes_and_tenants_change_neither_results_nor_order() {
    let mine = || {
        vec![text(1, "alpha beta beta"), text(2, "alpha gamma"), text(3, "gamma delta alpha alpha")]
    };
    let (_dir, index) = index(&mine());
    let queries = ["alpha", "beta gamma", "gamma delta", "alpha beta gamma delta"];
    let before = queries.map(|query| find(&index, query));
    let similar = ScopePath::parse("org:demo/ws:ab").unwrap();
    let mut others = Vec::new();
    for id in 0..300 {
        // Makes one word common and the others rare across the whole index.
        let words = "gamma gamma gamma filler filler filler";
        others.push(Event { tenant: OTHER, ..text(1000 + id, words) });
        others.push(Event { scope: similar.clone(), ..text(2000 + id, words) });
    }
    apply(&index, &others, 2);
    assert_eq!(queries.map(|query| find(&index, query)), before);
}

#[test]
fn the_order_does_not_depend_on_how_the_index_is_divided() {
    let texts = || (1..200).map(|id| text(id, &format!("alpha w{} w{}", id % 7, id % 3)));
    let (_dir, whole) = index(&texts().collect::<Vec<_>>());
    let dir = tempdir().unwrap();
    let pieces = Generation::create(dir.path()).unwrap();
    for text in texts() {
        apply(&pieces, &[text], 1);
    }
    for query in ["alpha w1", "w0 w2 w5", "w6"] {
        assert_eq!(find(&pieces, query), find(&whole, query), "{query}");
    }
}

#[test]
fn updates_replace_and_remove_and_can_be_repeated() {
    let (dir, index) = index(&[text(1, "old words"), text(2, "stays")]);
    let replaced = || Event { revision: 7, ..text(1, "new words") };
    for _ in 0..3 {
        apply(&index, &[replaced()], 7);
        assert_eq!((find(&index, "words"), find(&index, "old")), (vec![1], vec![]));
    }
    // Several changes to one event in one commit.
    let removed = || Event { text: None, ..text(1, "") };
    apply(&index, &[removed(), replaced(), removed()], 8);
    assert_eq!((find(&index, "words"), find(&index, "stays")), (vec![], vec![2]));
    drop(index);
    let index = Generation::open(dir.path()).unwrap();
    assert_eq!((find(&index, "words"), find(&index, "stays")), (vec![], vec![2]));
    assert_eq!(index.positions().unwrap(), Positions::from([(TENANT, 8)]));
}

fn files(dir: &Path) -> Vec<std::path::PathBuf> {
    let entries = std::fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().path());
    let mut files: Vec<_> =
        entries.filter(|path| path.extension().is_none_or(|kind| kind != "lock")).collect();
    files.sort();
    files
}

#[test]
fn a_missing_or_damaged_file_is_noticed_when_opening() {
    let (dir, index) = index(&[text(1, "alpha beta")]);
    drop(index);
    assert!(Generation::open(dir.path()).is_ok());
    let files = files(dir.path());
    assert!(files.len() > 4, "{files:?}");
    for file in files {
        let whole = std::fs::read(&file).unwrap();
        let mut flipped = whole.clone();
        let middle = flipped.len() / 2;
        flipped[middle] ^= 1;
        for damaged in [&whole[..whole.len() / 2], &flipped, &[]] {
            std::fs::write(&file, damaged).unwrap();
            assert!(Generation::open(dir.path()).is_err(), "{file:?}, {} bytes", damaged.len());
        }
        std::fs::remove_file(&file).unwrap();
        assert!(Generation::open(dir.path()).is_err(), "{file:?} is gone");
        std::fs::write(&file, whole).unwrap();
    }
    assert!(Generation::open(dir.path()).is_ok());
}

#[test]
fn a_damaged_byte_in_the_small_files_is_always_noticed() {
    let (dir, index) = index(&[text(1, "alpha beta"), text(2, "beta")]);
    apply(&index, &[Event { text: None, ..text(2, "") }], 1234);
    drop(index);
    for name in ["meta.json", ".managed.json"] {
        let file = dir.path().join(name);
        let whole = std::fs::read(&file).unwrap();
        for at in 0..whole.len() {
            let mut damaged = whole.clone();
            damaged[at] ^= 1;
            std::fs::write(&file, &damaged).unwrap();
            assert!(Generation::open(dir.path()).is_err(), "byte {at} of {name}");
        }
        std::fs::write(&file, whole).unwrap();
    }
    assert_eq!(find(&Generation::open(dir.path()).unwrap(), "beta"), [1]);
}

#[test]
fn a_long_query_keeps_its_first_words_in_any_script() {
    let (_dir, index) = index(&[text(1, "zephyr"), text(2, "निर्देशिका")]);
    let filler = (0..64).map(|n| format!(" word{n}")).collect::<Vec<_>>().concat();
    assert_eq!(find(&index, &format!("निर्देशिका{filler}")), [2]);
    assert_eq!(find(&index, &format!("zephyr zephyr निर्देशिका{filler}")).len(), 2);
}

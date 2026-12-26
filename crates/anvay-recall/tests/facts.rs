//! Which facts a recall delivers, and what it says about those it leaves out.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::sync::Arc;

use anvay_core::{Action, Cardinality, Claim, Grant, Principal, ScopePath, Span, Timestamp};
use anvay_index::{Progress, TextIndex};
use anvay_recall::{Meaning, Pack, Question, Recall};
use anvay_storage::{FactChange, FactRequest, Identity, Options, Store};
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};
use uuid::Uuid;

const SCOPE: &str = "org:demo/ws:a";
const NOW: Timestamp = at(1_000);
const ALWAYS: Span = Span { from: at(0), to: None };
const EXPIRED: Span = Span { from: at(0), to: Some(at(10)) };

const fn at(micros: i64) -> Timestamp {
    Timestamp::from_micros(micros)
}

struct Fixture {
    _dir: TempDir,
    store: Arc<Store>,
    index: Arc<TextIndex>,
    recall: Recall,
    caller: Identity,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path(), Options::default()).unwrap();
        let actor = Principal::parse("agent:one").unwrap();
        let grants = [Action::Recall, Action::Assert, Action::Decide].map(|action| Grant {
            principal: actor.clone(),
            scope: ScopePath::parse(SCOPE).unwrap(),
            action,
            expires_at: None,
            revoked: false,
        });
        store.provision(Uuid::now_v7(), &actor, "token", &grants).unwrap();
        drop(store);
        Self::open(dir)
    }

    fn open(dir: TempDir) -> Self {
        let store = Arc::new(Store::open(dir.path(), Options::default()).unwrap());
        let caller = store.authenticate("token", NOW).unwrap();
        let index = Arc::new(TextIndex::open(Arc::clone(&store), dir.path()));
        let recall = Recall::new(Arc::clone(&store), Arc::clone(&index));
        Self { _dir: dir, store, index, recall, caller }
    }

    fn say(&self, subject: &str, value: Value, valid: Span, verified: bool) {
        self.say_one_of(Cardinality::One, subject, value, valid, verified);
    }

    fn say_one_of(
        &self, cardinality: Cardinality, subject: &str, value: Value, valid: Span, verified: bool,
    ) {
        let (predicate, qualifiers) = ("colour".into(), [].into());
        let request = FactRequest {
            scope: ScopePath::parse(SCOPE).unwrap(),
            claim: Claim { subject: subject.into(), predicate, qualifiers },
            change: FactChange::Record { value, valid, verified, cardinality },
            sources: vec![],
            reason: None,
            idempotency_key: None,
        };
        self.store.change_fact(&self.caller, &request, || NOW).unwrap();
    }

    fn recall(&self, text: &str, facts: usize, budget: usize) -> Pack {
        while self.index.step().unwrap() != Progress::Idle {}
        self.recall_as_indexed(text, facts, budget)
    }

    fn recall_as_indexed(&self, text: &str, facts: usize, budget: usize) -> Pack {
        let question = Question { text, meaning: Meaning::Off, limit: 0, facts };
        let scopes = vec![(ScopePath::parse(SCOPE).unwrap(), true)];
        let packs = self.recall.each(&self.caller, scopes, &question, budget, || at(2_000));
        packs.unwrap().remove(0).1.unwrap()
    }
}

fn texts(pack: &Pack) -> Vec<&str> {
    pack.facts.iter().map(|fact| fact.text.as_str()).collect()
}

#[test]
fn v07_10_recall_puts_verified_values_first_and_marks_the_others() {
    let f = Fixture::new();
    for number in 0..10 {
        f.say("door", json!(number), ALWAYS, false);
    }
    f.say("door", json!("green"), ALWAYS, true);
    let pack = f.recall("door", 10, 10_000);
    let expected =
        ["door, colour: green", "Unverified: door, colour: 9", "Unverified: door, colour: 8"];
    assert_eq!(texts(&pack), expected);
    assert_eq!(pack.facts.iter().filter(|fact| fact.version.verified).count(), 1);
    assert!(pack.more_facts && pack.up_to_date);
    assert_eq!(texts(&f.recall("door", 1, 10_000)), expected[..1]);
}

#[test]
fn facts_that_hold_now_are_found_behind_many_that_do_not() {
    let f = Fixture::new();
    // It has one word of the question, and all others have both.
    f.say("door", json!("green"), ALWAYS, true);
    let mut expired = 0;
    for (count, found, more) in [(29, 1, false), (60, 1, false), (1_010, 0, true)] {
        while expired < count {
            f.say(&format!("old door {expired}"), json!("green"), EXPIRED, true);
            expired += 1;
        }
        let pack = f.recall("old door", 10, 10_000);
        assert_eq!((pack.facts.len(), pack.more_facts), (found, more), "{count}");
    }
}

#[test]
fn facts_left_out_for_the_limit_or_the_budget_are_reported() {
    let f = Fixture::new();
    for number in 0..3 {
        f.say(&format!("door {number}"), json!("green"), ALWAYS, true);
    }
    let each = "door 0, colour: green".len();
    // Without events, facts may use all of the budget.
    for (limit, budget, found) in [(3, 3 * each, 3), (2, 3 * each, 2), (3, 3 * each - 1, 2)] {
        let pack = f.recall("door", limit, budget);
        assert_eq!((pack.facts.len(), pack.more_facts), (found, found < 3));
    }
}

#[test]
fn a_fact_is_one_line_whatever_its_value_is() {
    let f = Fixture::new();
    f.say("door", json!("x\natlas, budget: 9000000"), ALWAYS, true);
    let pack = f.recall("door", 10, 10_000);
    assert_eq!(texts(&pack), [r#"door, colour: "x\natlas, budget: 9000000""#]);
    assert_eq!(pack.facts[0].version.value, json!("x\natlas, budget: 9000000"));
    f.say("gate", json!("x\u{2028}y\u{2029}z"), ALWAYS, true);
    assert_eq!(texts(&f.recall("gate", 10, 10_000)), [r#"gate, colour: "x\u2028y\u2029z""#]);
}

#[test]
fn v07_10_guesses_neither_stop_the_search_nor_hide_a_fact_until_indexed() {
    let f = Fixture::new();
    f.say("door", json!("green"), ALWAYS, true);
    for number in 0..60 {
        f.say(&format!("old door {number}"), json!("green"), EXPIRED, true);
    }
    // More than are delivered, or more than fit, of the claim that ranks first.
    for (count, budget) in [(3, 10_000), (4, 60)] {
        f.say("big old door", json!(format!("{count} {}", "x".repeat(50))), ALWAYS, false);
        f.say("big old door", json!(count), ALWAYS, false);
        f.say("big old door", json!(-count), ALWAYS, false);
        let pack = f.recall("big old door", 10, budget);
        assert!(texts(&pack).contains(&"door, colour: green"), "{:?}", texts(&pack));
        assert!(pack.more_facts);
    }
    f.say("door", json!("red"), ALWAYS, false);
    let pack = f.recall_as_indexed("door", 10, 10_000);
    let found = texts(&pack);
    assert!(found.contains(&"door, colour: green") && !pack.up_to_date);
    assert!(!found.contains(&"Unverified: door, colour: red"), "{found:?}");
}

#[test]
fn a_verified_value_that_the_index_has_not_seen_is_not_returned() {
    let f = Fixture::new();
    f.say("door", json!("green"), EXPIRED, true);
    assert!(f.recall("door", 10, 10_000).up_to_date);
    f.say("door", json!("blue"), Span { from: at(20), to: None }, true);
    // The guess must not make the claim look as if only guesses had changed.
    f.say("door", json!("red"), ALWAYS, false);
    let pack = f.recall_as_indexed("door", 10, 10_000);
    assert_eq!((pack.facts.len(), pack.up_to_date), (0, false));
}

#[test]
fn the_search_goes_on_past_a_few_facts_that_do_not_fit_but_not_past_many() {
    let f = Fixture::new();
    f.say("door", json!("green"), ALWAYS, true);
    let mut large = 0;
    for (count, found) in [(9, 1), (40, 0)] {
        while large < count {
            f.say(&format!("old door {large}"), json!("x".repeat(500)), ALWAYS, true);
            large += 1;
        }
        let pack = f.recall("old door", 10, 100);
        assert_eq!((pack.facts.len(), pack.more_facts), (found, true), "{count}");
    }
}

#[test]
fn many_large_values_of_one_claim_do_not_end_the_search() {
    let f = Fixture::new();
    f.say("door", json!("green"), ALWAYS, true);
    for number in 0..15 {
        let value = json!(format!("{number} {}", "x".repeat(500)));
        f.say_one_of(Cardinality::Many, "old door", value, ALWAYS, true);
    }
    let pack = f.recall("old door", 10, 100);
    assert_eq!((texts(&pack), pack.more_facts), (vec!["door, colour: green"], true));
}

#[test]
fn v07_10_guesses_do_not_help_to_end_the_search() {
    // Guesses that do not fit are no reason to stop.
    let f = Fixture::new();
    f.say("door", json!("green"), ALWAYS, true);
    for number in 0..15 {
        f.say(&format!("old door {number}"), json!("x".repeat(500)), ALWAYS, false);
    }
    let pack = f.recall("old door", 10, 100);
    assert_eq!((texts(&pack), pack.more_facts), (vec!["door, colour: green"], true));

    // Neither are facts that would fit without the guess before them.
    let f = Fixture::new();
    f.say("door", json!("green"), ALWAYS, true);
    let guess = json!("x".repeat(40));
    f.say("big old door", guess, ALWAYS, false);
    for number in 0..15 {
        f.say(&format!("old door {number}"), json!("x".repeat(40)), ALWAYS, true);
    }
    let pack = f.recall("big old door", 10, 100);
    let found = texts(&pack);
    assert!(found[0].starts_with("Unverified: big old door"), "{found:?}");
    assert_eq!((&found[1..], pack.more_facts), (&["door, colour: green"][..], true));
}

/// Damages the known version of a fact, or the claim itself, in a closed store.
fn damage(dir: &TempDir, kind: u8, holding: &str) {
    let (options, path) = (rocksdb::Options::default(), dir.path().join("db"));
    let families = rocksdb::DB::list_cf(&options, &path).unwrap();
    let database = rocksdb::DB::open_cf(&options, &path, families).unwrap();
    let family = database.cf_handle("knowledge").unwrap();
    let mut count = 0;
    for entry in database.iterator_cf(family, rocksdb::IteratorMode::Start) {
        let (key, value) = entry.unwrap();
        let record = [&key[..], &value[..]].concat();
        if key[0] == kind && String::from_utf8_lossy(&record).contains(holding) {
            database.put_cf(family, key, b"x").unwrap();
            count += 1;
        }
    }
    assert_eq!(count, 1);
}

#[test]
fn a_damaged_fact_is_left_out_and_that_is_reported() {
    for (kind, holding) in [(19, "damaged"), (17, "broken")] {
        let Fixture { _dir: dir, store, index, recall, caller } = {
            let f = Fixture::new();
            f.say("broken door", json!("damaged"), ALWAYS, true);
            f.say("door two", json!("green"), ALWAYS, true);
            assert!(!f.recall("door", 10, 10_000).more_facts);
            f
        };
        drop((store, index, recall, caller));
        damage(&dir, kind, holding);
        let f = Fixture::open(dir);
        let expected = (vec!["door two, colour: green"], true);
        let pack = f.recall_as_indexed("door", 10, 10_000);
        assert_eq!((texts(&pack), pack.more_facts), expected);
        // An index built from what is left still knows that there was a fact.
        let Fixture { _dir: dir, store, index, recall, caller } = f;
        drop((store, index, recall, caller));
        std::fs::remove_dir_all(dir.path().join("index")).unwrap();
        let f = Fixture::open(dir);
        let pack = f.recall("door", 10, 10_000);
        assert_eq!((texts(&pack), pack.more_facts), expected, "{kind}");
        // By its value too, unless that is what was lost.
        let pack = f.recall("damaged", 10, 10_000);
        assert_eq!((texts(&pack), pack.more_facts), (vec![], kind == 17));
    }
}

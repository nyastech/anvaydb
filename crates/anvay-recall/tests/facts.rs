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
        let store = Arc::new(Store::open(dir.path(), Options::default()).unwrap());
        let actor = Principal::parse("agent:one").unwrap();
        let grants = [Action::Recall, Action::Assert, Action::Decide].map(|action| Grant {
            principal: actor.clone(),
            scope: ScopePath::parse(SCOPE).unwrap(),
            action,
            expires_at: None,
            revoked: false,
        });
        store.provision(Uuid::now_v7(), &actor, "token", &grants).unwrap();
        let caller = store.authenticate("token", NOW).unwrap();
        let index = Arc::new(TextIndex::open(Arc::clone(&store), dir.path()));
        let recall = Recall::new(Arc::clone(&store), Arc::clone(&index));
        Self { _dir: dir, store, index, recall, caller }
    }

    fn say(&self, subject: &str, value: Value, valid: Span, verified: bool) {
        let (predicate, qualifiers) = ("colour".into(), [].into());
        let request = FactRequest {
            scope: ScopePath::parse(SCOPE).unwrap(),
            claim: Claim { subject: subject.into(), predicate, qualifiers },
            change: FactChange::Record { value, valid, verified, cardinality: Cardinality::One },
            sources: vec![],
            reason: None,
            idempotency_key: None,
        };
        self.store.change_fact(&self.caller, &request, || NOW).unwrap();
    }

    fn recall(&self, text: &str, facts: usize, budget: usize) -> Pack {
        while self.index.step().unwrap() != Progress::Idle {}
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
}

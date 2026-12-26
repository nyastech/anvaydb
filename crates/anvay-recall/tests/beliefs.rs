//! V08a: which beliefs and episodes a recall delivers.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::collections::BTreeMap;
use std::sync::Arc;

use anvay_core::{
    Action, CaptureRequest, Cardinality, Claim, Content, Grant, Modality, Principal, ScopePath,
    Span, Timestamp,
};
use anvay_index::{Progress, TextIndex};
use anvay_recall::{Pack, Question, Recall};
use anvay_storage::{FactChange, FactRequest, Identity, Options, Store};
use serde_json::json;
use tempfile::{TempDir, tempdir};
use uuid::Uuid;

const SCOPE: &str = "org:demo/ws:a";
const NOW: Timestamp = at(1_000);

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

type Names<'a> = &'a [(&'a str, &'a str)];

fn names(of: Names<'_>) -> BTreeMap<String, String> {
    of.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())).collect()
}

impl Fixture {
    fn new() -> Self {
        let dir = tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path(), Options::default()).unwrap());
        let actor = Principal::parse("agent:one").unwrap();
        let grants =
            [Action::Capture, Action::Recall, Action::Erase, Action::Assert].map(|action| Grant {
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

    fn capture(&self, content: Content, modality: Modality, observed: i64, label: &str) -> Uuid {
        let request = CaptureRequest {
            scope: ScopePath::parse(SCOPE).unwrap(),
            modality,
            content,
            observed_at: at(observed),
            labels: vec![label.into()],
            idempotency_key: None,
        };
        self.store.capture(&self.caller, &request, || NOW).unwrap().event_id
    }

    fn review(&self, subject: &str, campaign: Names<'_>, reviewer: &str, decision: &str) -> Uuid {
        let review = json!({ "subject": subject, "campaign": names(campaign),
            "reviewer": format!("user:{reviewer}"), "decision": decision });
        let content = Content::Json { data: json!({ "review": review }) };
        self.capture(content, Modality::Feedback, 500, "x")
    }

    fn say(&self, text: &str, modality: Modality, observed: i64, label: &str) -> Uuid {
        self.capture(Content::Text { text: text.into() }, modality, observed, label)
    }

    fn erase(&self, ids: &[Uuid]) {
        let scope = ScopePath::parse(SCOPE).unwrap();
        self.store.erase_events(&self.caller, &scope, ids, || NOW).unwrap();
    }

    fn catch_up(&self) {
        while self.index.step().unwrap() != Progress::Idle {}
    }

    fn ask(&self, question: &Question<'_>, budget: usize) -> Pack {
        let scopes = vec![(ScopePath::parse(SCOPE).unwrap(), true)];
        let packs = self.recall.each(&self.caller, scopes, question, budget, || at(2_000));
        packs.unwrap().remove(0).1.unwrap()
    }

    fn beliefs(&self, text: &str, campaign: Names<'_>, beliefs: usize) -> Pack {
        self.catch_up();
        let campaign = &names(campaign);
        self.ask(&Question { beliefs, campaign, ..Question::new(text) }, 10_000)
    }
}

fn texts(pack: &Pack) -> Vec<&str> {
    pack.beliefs.iter().map(|belief| belief.text.as_str()).collect()
}

const PAYROLL: Names<'_> = &[("country", "us"), ("product", "payroll")];

#[test]
fn v08a_05_a_lesson_is_returned_only_where_it_applies() {
    let f = Fixture::new();
    f.review("directories", PAYROLL, "asha", "reject");
    let small = [PAYROLL, &[("size", "small")]].concat();
    let lesson = "directories: rejected, 0 for and 1 against (country: us, product: payroll)";
    for campaign in [PAYROLL, &small] {
        let pack = f.beliefs("directories", campaign, 10);
        assert_eq!(texts(&pack), [lesson]);
        assert!(!pack.other_campaigns && !pack.more_beliefs && pack.up_to_date);
        assert_eq!(pack.events, []);
    }
    let british = [("country", "uk"), ("product", "payroll")];
    let suppliers = [("country", "us"), ("product", "suppliers")];
    for campaign in [&british[..], &suppliers, &PAYROLL[..1], &[]] {
        let pack = f.beliefs("directories", campaign, 10);
        assert_eq!((texts(&pack), pack.other_campaigns), (vec![], true), "{campaign:?}");
    }
    assert!(!f.beliefs("payslips", &[], 10).other_campaigns);
    assert!(!f.beliefs("directories", &[], 0).other_campaigns);
    f.review("directories", &[], "asha", "approve");
    let pack = f.beliefs("directories", &[], 10);
    assert_eq!(texts(&pack), ["directories: approved, 1 for and 0 against"]);
}

#[test]
fn v08a_02_beliefs_with_the_clearest_votes_come_first_and_both_sides_are_told() {
    let f = Fixture::new();
    for reviewer in ["asha", "ben", "cleo"] {
        f.review("yellow pages", &[], reviewer, "reject");
        f.review(
            "phone pages",
            &[],
            reviewer,
            if reviewer == "ben" { "approve" } else { "reject" },
        );
    }
    f.review("blue pages", &[], "asha", "approve");
    f.review("blue pages", &[], "ben", "reject");
    let pack = f.beliefs("pages", &[], 10);
    let expected = [
        "yellow pages: rejected, 0 for and 3 against",
        "phone pages: rejected, 1 for and 2 against",
        "blue pages: reviewers disagree, 1 for and 1 against",
    ];
    assert_eq!(texts(&pack), expected);
    assert_eq!(pack.beliefs[2].decision, None);
    assert_eq!(pack.beliefs[1].approved_by.len(), 1);
    let scores = pack.beliefs.iter().map(|belief| (belief.score() * 100.0).round());
    assert_eq!(scores.collect::<Vec<_>>(), [80.0, 60.0, 50.0]);
    let pack = f.beliefs("pages", &[], 2);
    assert_eq!((pack.beliefs.len(), pack.more_beliefs), (2, true));
}

#[test]
fn beliefs_that_apply_are_found_behind_many_that_do_not() {
    let f = Fixture::new();
    for number in 0..60 {
        f.review("pages", &[("number", &number.to_string())], "asha", "reject");
    }
    f.review("the pages of the oldest of all printed directories", &[], "asha", "reject");
    let pack = f.beliefs("pages", &[], 1);
    assert_eq!(pack.beliefs.len(), 1);
    assert!(pack.other_campaigns);
}

#[test]
fn v08a_06_an_erased_or_new_belief_that_the_index_has_not_followed_is_never_wrong() {
    let f = Fixture::new();
    let review = f.review("pages", &[], "asha", "reject");
    f.catch_up();
    let ask = || f.ask(&Question { beliefs: 5, ..Question::new("pages") }, 10_000);
    assert!(ask().up_to_date);
    // Votes for what the index knows count at once.
    f.review("pages", &[], "ben", "reject");
    assert_eq!(texts(&ask()), ["pages: rejected, 0 for and 2 against"]);
    f.review("other pages", &[], "ben", "reject");
    let pack = ask();
    assert_eq!((pack.beliefs.len(), pack.up_to_date), (1, false));
    let ids: Vec<_> = pack.beliefs[0].rejected_by.iter().copied().chain([review]).collect();
    f.erase(&ids);
    assert_eq!(ask().beliefs, []);
    assert_eq!(f.beliefs("pages", &[], 5).beliefs.len(), 1);
}

#[test]
fn beliefs_take_at_most_a_quarter_of_the_text() {
    let f = Fixture::new();
    for number in 0..10 {
        f.review(&format!("pages {number}"), &[], "asha", "reject");
    }
    f.catch_up();
    let pack = f.ask(&Question { beliefs: 10, limit: 5, ..Question::new("pages") }, 400);
    assert_eq!((pack.beliefs.len(), pack.more_beliefs), (2, true));
    let bytes: usize = pack.events.iter().map(|event| event.text.len()).sum();
    let of_beliefs: usize = texts(&pack).iter().map(|text| text.len()).sum();
    assert!(bytes > 100 && of_beliefs <= 100 && bytes + of_beliefs <= 400, "{bytes}");
}

#[test]
fn v08a_17_a_recall_returns_the_episodes_of_the_events_it_found() {
    let f = Fixture::new();
    let told = Modality::Observation;
    f.say("alpha list opened", told, 10, "run:1");
    let closed = f.say("closed the window", told, 30, "run:1");
    let judged = f.say("These are resellers.", Modality::Feedback, 20, "run:1");
    f.say("alpha again", told, 40, "conversation:2");
    f.say("alpha alone", told, 50, "team:3");
    f.say("beta", told, 60, "run:4");
    f.catch_up();
    let ask = |limit, episodes, budget| {
        f.ask(&Question { limit, episodes, ..Question::new("alpha opened") }, budget)
    };
    let pack = ask(10, 10, 10_000);
    assert_eq!((pack.events.len(), pack.episodes.len()), (3, 2));
    let first = &pack.episodes[0];
    assert_eq!((first.label.as_str(), first.count, first.more), ("run:1", 3, false));
    assert_eq!((first.started_at, first.ended_at), (at(10), at(30)));
    assert_eq!(first.text, "These are resellers.\nalpha list opened\nclosed the window");
    assert_eq!(first.events[0], judged);
    // Also without the events themselves.
    let alone = ask(0, 1, 10_000);
    assert_eq!((alone.events.len(), &alone.episodes[..]), (0, &pack.episodes[..1]));
    assert_eq!(ask(10, 0, 10_000).episodes, []);
    let short = ask(10, 10, 800);
    let bytes: usize = short.episodes.iter().map(|episode| episode.text.len()).sum();
    assert!(bytes > 50 && bytes <= 100, "{bytes}");
    f.erase(&[closed, judged]);
    assert_eq!(ask(10, 1, 10_000).episodes[0].text, "alpha list opened");
}

#[test]
fn a_question_for_nothing_reads_nothing() {
    let f = Fixture::new();
    f.review("pages", &[], "asha", "reject");
    f.catch_up();
    let pack = f.ask(&Question::new("pages"), 10_000);
    assert!(pack.events.is_empty() && pack.beliefs.is_empty() && pack.episodes.is_empty());
}

#[test]
fn all_texts_together_stay_within_the_budget() {
    let f = Fixture::new();
    let scope = ScopePath::parse(SCOPE).unwrap();
    let claim = |number: usize| Claim {
        subject: format!("pages {number}"),
        predicate: "colour".into(),
        qualifiers: [].into(),
    };
    for number in 0..20 {
        f.review(&format!("pages {number}"), &[], "asha", "reject");
        f.say("pages of a run", Modality::Observation, number, "run:1");
        let change = FactChange::Record {
            value: json!("green"),
            valid: Span { from: at(0), to: None },
            verified: false,
            cardinality: Cardinality::One,
        };
        let request = FactRequest {
            scope: scope.clone(),
            claim: claim(usize::try_from(number).unwrap()),
            change,
            sources: vec![],
            reason: None,
            idempotency_key: None,
        };
        f.store.change_fact(&f.caller, &request, || NOW).unwrap();
    }
    f.catch_up();
    for limit in [0, 10] {
        for budget in [0, 100, 400, 1_000] {
            let all =
                Question { limit, facts: 20, beliefs: 20, episodes: 5, ..Question::new("pages") };
            let pack = f.ask(&all, budget);
            let facts: usize = pack.facts.iter().map(|fact| fact.text.len()).sum();
            let events: usize = pack.events.iter().map(|event| event.text.len()).sum();
            let episodes: usize = pack.episodes.iter().map(|episode| episode.text.len()).sum();
            let beliefs: usize = texts(&pack).iter().map(|text| text.len()).sum();
            assert!(facts + events + episodes + beliefs <= budget, "{limit} {budget}");
            assert!(budget < 400 || (facts > 0 && beliefs > 0 && episodes > 0));
        }
    }
}

#[test]
fn v08a_22_a_belief_says_that_not_all_of_its_reviews_count() {
    let f = Fixture::new();
    f.review("pages", &[], "ben", "reject");
    f.catch_up();
    let ask = || f.ask(&Question { beliefs: 5, ..Question::new("pages") }, 10_000);
    assert!(!ask().beliefs[0].more_reviews);
    for _ in 0..1_000 {
        f.review("pages", &[], "asha", "reject");
    }
    let found = ask().beliefs.remove(0);
    assert_eq!((found.more_reviews, found.rejections), (true, 1));
    assert_eq!(found.rejected_by.len(), 16);
}

#[test]
fn v08a_22_a_belief_whose_reviews_were_not_all_read_is_not_left_out_silently() {
    let fixture = Fixture::new();
    fixture.review("directories", &[], "ben", "reject");
    let moved = |subject: &str, observed: i64| {
        let review = json!({ "subject": subject, "reviewer": "user:asha", "decision": "reject",
            "id": "r1" });
        let content = Content::Json { data: json!({ "review": review }) };
        fixture.capture(content, Modality::Feedback, observed, "x");
    };
    // As many as are read of one belief. The last review of this ID is about another one.
    (0..1_000).for_each(|_| moved("directories", 500));
    moved("brokers", 600);
    let pack = fixture.beliefs("directories", &[], 5);
    assert_eq!((texts(&pack), pack.more_beliefs), (vec![], true));
}

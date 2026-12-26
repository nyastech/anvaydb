#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::sync::Arc;

use anvay_core::{
    Action, CaptureRequest, Content, Grant, Modality, Principal, ScopePath, Timestamp,
};
use anvay_index::{Progress, TextIndex};
use anvay_recall::{Meaning, Pack, Question, Recall, RecallError};
use anvay_storage::{Identity, Options, Store, StoreError};
use tempfile::{TempDir, tempdir};
use uuid::Uuid;

const NOW: Timestamp = Timestamp::from_micros(1_000);
const LATER: Timestamp = Timestamp::from_micros(2_000);
const SCOPE: &str = "org:demo/ws:a";
const TEXT_BUDGET: usize = 10_000;

fn scope(raw: &str) -> ScopePath {
    ScopePath::parse(raw).unwrap()
}

fn grant(raw: &str, action: Action) -> Grant {
    Grant {
        principal: Principal::parse("agent:one").unwrap(),
        scope: scope(raw),
        action,
        expires_at: None,
        revoked: false,
    }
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
        let grants = [grant(SCOPE, Action::Capture), grant(SCOPE, Action::Recall)];
        let caller = provision(&store, "token", &grants);
        let index = Arc::new(TextIndex::open(Arc::clone(&store), dir.path()));
        let recall = Recall::new(Arc::clone(&store), Arc::clone(&index));
        Self { _dir: dir, store, index, recall, caller }
    }

    fn capture(&self, text: &str) -> Uuid {
        capture(&self.store, &self.caller, SCOPE, text, NOW)
    }

    fn catch_up(&self) {
        while self.index.step().unwrap() != Progress::Idle {}
    }

    fn recall(&self, query: &str, limit: usize, budget: usize) -> Result<Pack, RecallError> {
        self.catch_up();
        self.recall_between(query, limit, budget, || ())
    }

    /// Runs `change` after the search and before its results are read.
    fn recall_between(
        &self, query: &str, limit: usize, budget: usize, change: impl FnOnce(),
    ) -> Result<Pack, RecallError> {
        let question = Question { text: query, meaning: Meaning::Off, limit, facts: 0 };
        let found = self.recall.search(&self.caller, &scope(SCOPE), &question, || NOW)?;
        change();
        self.recall.deliver(&self.caller, found, budget, || LATER)
    }
}

fn provision(store: &Store, token: &str, grants: &[Grant]) -> Identity {
    let actor = Principal::parse("agent:one").unwrap();
    store.provision(Uuid::now_v7(), &actor, token, grants).unwrap();
    store.authenticate(token, NOW).unwrap()
}

fn capture(
    store: &Store, caller: &Identity, raw: &str, text: &str, observed_at: Timestamp,
) -> Uuid {
    let request = CaptureRequest {
        scope: scope(raw),
        modality: Modality::Feedback,
        content: Content::Text { text: text.into() },
        observed_at,
        labels: vec![],
        idempotency_key: None,
    };
    store.capture(caller, &request, || NOW).unwrap().event_id
}

fn ids(pack: &Pack) -> Vec<Uuid> {
    pack.events.iter().map(|found| found.event_id).collect()
}

fn assert_denied(result: &Result<Pack, RecallError>) {
    assert!(matches!(result, Err(RecallError::Store(StoreError::Denied))), "{result:?}");
}

#[test]
fn v09a_01_the_best_match_is_first_and_ties_go_to_the_newest_then_by_id() {
    let f = Fixture::new();
    let one = f.capture("alpha other words");
    let both = f.capture("alpha beta words");
    let new = capture(&f.store, &f.caller, SCOPE, "alpha other words", LATER);
    let same = f.capture("alpha other words");
    f.capture("nothing in common");
    let mut tied = [one, same];
    tied.sort_unstable_by(|a, b| b.cmp(a));
    let expected = vec![both, new, tied[0], tied[1]];
    for _ in 0..5 {
        assert_eq!(ids(&f.recall("beta alpha", 10, TEXT_BUDGET).unwrap()), expected);
    }
    assert_eq!(ids(&f.recall("beta alpha", 2, TEXT_BUDGET).unwrap()), expected[..2]);
}

#[test]
fn v09a_06_access_that_ends_after_the_search_stops_delivery() {
    let f = Fixture::new();
    f.capture("alpha");
    f.catch_up();
    let tenant = f.caller.tenant();
    let put = |change: fn(&mut Grant)| {
        let mut grant = grant(SCOPE, Action::Recall);
        change(&mut grant);
        f.store.put_grant(tenant, &grant).unwrap();
    };
    let run = |change: &dyn Fn()| f.recall_between("alpha", 10, TEXT_BUDGET, change);
    assert_eq!(run(&|| ()).unwrap().events.len(), 1);
    assert_denied(&run(&|| put(|grant| grant.revoked = true)));
    // Nor does a new search start.
    assert_denied(&run(&|| ()));
    // It is still valid during the search, and expires before delivery.
    put(|grant| grant.expires_at = Some(LATER));
    assert_denied(&run(&|| ()));
    put(|_| ());
    assert_eq!(run(&|| ()).unwrap().events.len(), 1);
    assert_denied(&run(&|| f.store.revoke_credential("token").unwrap()));
}

#[test]
fn v09a_07_data_the_caller_cannot_read_changes_nothing() {
    let f = Fixture::new();
    let other_scope = "org:demo/ws:b";
    f.store.put_grant(f.caller.tenant(), &grant(other_scope, Action::Capture)).unwrap();
    let stranger = provision(&f.store, "other", &[grant(SCOPE, Action::Capture)]);
    f.capture("alpha beta");
    f.capture("alpha alpha gamma");
    f.capture("beta gamma");
    let queries = ["alpha", "beta alpha", "gamma beta", "alpha beta gamma"];
    let before = queries.map(|query| f.recall(query, 10, TEXT_BUDGET).unwrap());
    // Enough to reverse which words are rare over the whole index.
    for n in 0..300 {
        let word = ["alpha", "beta beta"][usize::from(n % 3 == 0)];
        capture(&f.store, &stranger, SCOPE, word, LATER);
        capture(&f.store, &f.caller, other_scope, word, LATER);
    }
    assert_eq!(queries.map(|query| f.recall(query, 10, TEXT_BUDGET).unwrap()), before);
    // Not even that the index is behind for others.
    capture(&f.store, &f.caller, other_scope, "alpha", LATER);
    capture(&f.store, &stranger, SCOPE, "alpha", LATER);
    assert_eq!(f.recall_between("alpha", 10, TEXT_BUDGET, || ()).unwrap(), before[0]);
}

#[test]
fn v09a_08_events_that_change_after_the_search_are_not_delivered() {
    let f = Fixture::new();
    let ids_ = ["alpha one", "alpha two", "alpha three"].map(|text| f.capture(text));
    f.catch_up();
    let tenant = f.caller.tenant();
    let pack = f
        .recall_between("alpha", 10, TEXT_BUDGET, || {
            f.store.remove_event(tenant, ids_[0]).unwrap();
            let content = Content::Text { text: "no longer a match".into() };
            f.store.replace_event(tenant, ids_[1], content).unwrap();
        })
        .unwrap();
    assert_eq!(ids(&pack), [ids_[2]]);
    // The replaced event may still match, so this answer is not complete.
    assert!(!pack.up_to_date);
    // Others take the place of those left out.
    let more: Vec<Uuid> = (0..5).map(|n| f.capture(&format!("alpha {n}"))).collect();
    f.catch_up();
    let remove = || {
        for id in &more[..3] {
            f.store.remove_event(tenant, *id).unwrap();
        }
    };
    assert_eq!(f.recall_between("alpha", 3, TEXT_BUDGET, remove).unwrap().events.len(), 3);
}

#[test]
fn v09a_09_texts_are_cut_to_the_budget_and_marked() {
    let f = Fixture::new();
    let short = f.capture("naïve");
    let long = f.capture(&format!("naïve {}", "é€😀".repeat(500)));
    for budget in 0..60 {
        let pack = f.recall("naïve", 10, budget).unwrap();
        let mut found = ids(&pack);
        found.sort_unstable();
        assert_eq!(found, [short, long]);
        assert!(pack.events.iter().map(|found| found.text.len()).sum::<usize>() <= budget);
        for found in &pack.events {
            assert_eq!(found.scope, scope(SCOPE));
            assert_eq!(found.truncated, found.event_id == long || found.text != "naïve");
            assert!("naïve".starts_with(&found.text) || found.text.starts_with("naïve"));
        }
        // What the short one does not need goes to the long one.
        if budget == 40 {
            let total: usize = pack.events.iter().map(|found| found.text.len()).sum();
            assert!(total > 26, "{total}");
        }
    }
    assert!(!f.recall("naïve", 10, 100_000).unwrap().events.iter().any(|found| found.truncated));
}

#[test]
fn changes_waiting_in_another_scope_do_not_show() {
    let f = Fixture::new();
    let hidden = "org:demo/ws:hidden";
    f.store.put_grant(f.caller.tenant(), &grant(hidden, Action::Capture)).unwrap();
    f.capture("alpha");
    let before = f.recall("alpha", 10, TEXT_BUDGET).unwrap();
    assert!(before.up_to_date);
    for _ in 0..300 {
        capture(&f.store, &f.caller, hidden, "alpha", NOW);
    }
    // The index has seen none of them.
    assert_eq!(f.recall_between("alpha", 10, TEXT_BUDGET, || ()).unwrap(), before);
    f.capture("alpha");
    assert!(!f.recall_between("alpha", 10, TEXT_BUDGET, || ()).unwrap().up_to_date);
}

const BATCH: [&str; 3] = [SCOPE, "org:demo/ws:b", "org:demo/ws:c"];

/// The events found in each scope of a batch, or nothing where it was denied, if
/// the grant of scope `ended` is revoked or expires between search and delivery.
fn batch_with_ending(f: &Fixture, ended: usize, revoked: bool) -> Vec<Option<usize>> {
    let change = |change: fn(&mut Grant)| {
        let mut grant = grant(BATCH[ended], Action::Recall);
        change(&mut grant);
        f.store.put_grant(f.caller.tenant(), &grant).unwrap();
    };
    if !revoked {
        change(|grant| grant.expires_at = Some(LATER));
    }
    let calls = std::cell::Cell::new(0);
    // Each scope reads the time twice: once its search has seen the grant, and at
    // its delivery.
    let clock = || {
        let call = calls.replace(calls.get() + 1);
        if revoked && call == 2 * ended {
            change(|grant| grant.revoked = true);
        }
        if call > 2 * ended { LATER } else { NOW }
    };
    let question = Question { text: "alpha", meaning: Meaning::Off, limit: 10, facts: 0 };
    let asked = BATCH.map(|raw| (scope(raw), true)).to_vec();
    let packs = f.recall.each(&f.caller, asked, &question, 1_000, clock).unwrap();
    packs.iter().map(|(_, pack)| pack.as_ref().map(|pack| pack.events.len())).collect()
}

#[test]
fn v02b_04_access_that_ends_during_a_batch_denies_only_its_own_scope() {
    let f = Fixture::new();
    let restore = || {
        for scope in BATCH {
            for action in [Action::Capture, Action::Recall] {
                f.store.put_grant(f.caller.tenant(), &grant(scope, action)).unwrap();
            }
        }
    };
    restore();
    for scope in BATCH {
        capture(&f.store, &f.caller, scope, "alpha", NOW);
    }
    f.catch_up();
    for ended in 0..BATCH.len() {
        for revoked in [true, false] {
            restore();
            let expected: Vec<_> = (0..BATCH.len()).map(|n| (n != ended).then_some(1)).collect();
            assert_eq!(batch_with_ending(&f, ended, revoked), expected, "{ended} {revoked}");
        }
    }
}

#[test]
fn a_scope_with_unsearchable_events_says_so() {
    let f = Fixture::new();
    assert!(matches!(f.recall_between("alpha", 1, 100, || ()), Err(RecallError::Unavailable(_))));
    f.capture("alpha");
    assert!(f.recall("alpha", 10, 100).unwrap().up_to_date);
    f.capture("alpha");
    let behind = f.recall_between("alpha", 10, 100, || ()).unwrap();
    assert_eq!((behind.up_to_date, behind.events.len()), (false, 1));
    assert!(f.recall("alpha", 10, 100).unwrap().up_to_date);
}

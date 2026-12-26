//! Compares reviews, promotions and erasures with a model that keeps a list of all that
//! ever happened, and decides each time from that alone.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use std::collections::BTreeSet;
use std::path::Path;

use anvay_core::Decision;
use anvay_storage::{Identity, Promotion, Question, Store, StoreError};
use serde_json::{Value, json};
use support::facts::{at, scope};
use support::reviews::{POLICIES, agent, person, promotion, send_review, topic};
use support::{NOW, SCOPE, open};
use uuid::Uuid;

// These match verification/V08a/workload.toml.
const SEED: u64 = 20_261_228;
const CHANGES: usize = 5_000;
/// Independent stores, each with its share of the changes.
const SHARES: usize = 4;
const TOPICS: usize = 8;
const REVIEWERS: usize = 5;

/// `SplitMix64`: small, seeded and stable across platforms.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        usize::try_from((z ^ (z >> 31)) % u64::try_from(limit).unwrap()).unwrap()
    }
}

#[derive(Clone, PartialEq)]
struct Said {
    topic: usize,
    approve: bool,
    reviewer: usize,
    id: Option<usize>,
    decided: usize,
}

struct Reviewed {
    id: Uuid,
    said: Said,
    stored: usize,
    erased: Option<usize>,
}

struct Policy {
    number: usize,
    approval: Uuid,
    reviews: BTreeSet<Uuid>,
}

#[derive(Default)]
struct Model {
    reviews: Vec<Reviewed>,
    policies: Vec<Policy>,
}

impl Model {
    /// Whether any other review that was there at the same time says otherwise later.
    fn counts(&self, review: &Reviewed) -> bool {
        let one = &review.said;
        review.erased.is_none()
            && !self.reviews.iter().any(|other| {
                let two = &other.said;
                let same_thread = one.id.is_some() && one.id == two.id;
                let differs = (one.topic, one.approve) != (two.topic, two.approve);
                let later = (two.decided, other.stored) > (one.decided, review.stored);
                one.reviewer == two.reviewer
                    && (one.topic == two.topic || same_thread)
                    && differs
                    && later
                    && other.erased.is_none_or(|erased| review.stored < erased)
            })
    }

    fn sources(&self, topic: usize, approve: bool) -> BTreeSet<Uuid> {
        let of = self.reviews.iter().filter(|review| {
            (review.said.topic, review.said.approve) == (topic, approve) && self.counts(review)
        });
        of.map(|review| review.id).collect()
    }

    fn reviewers(&self, topic: usize, approve: bool) -> usize {
        let sources = self.sources(topic, approve);
        let of = self.reviews.iter().filter(|review| sources.contains(&review.id));
        of.map(|review| review.said.reviewer).collect::<BTreeSet<_>>().len()
    }

    fn left(&self, topic: usize) -> BTreeSet<Uuid> {
        let of = self.reviews.iter().filter(|r| r.said.topic == topic && r.erased.is_none());
        of.map(|review| review.id).collect()
    }

    fn supported(&self) -> BTreeSet<usize> {
        let erased: BTreeSet<_> =
            self.reviews.iter().filter(|r| r.erased.is_some()).map(|r| r.id).collect();
        let left = self.policies.iter().filter(|policy| !policy.reviews.is_subset(&erased));
        left.map(|policy| policy.number).collect()
    }
}

struct Run {
    store: Store,
    agent: Identity,
    lena: Identity,
    random: Random,
    model: Model,
    clock: usize,
    wrong: usize,
}

fn written(said: &Said) -> Value {
    let day = said.decided + 1;
    // Every second one is about the same subject in a narrower campaign.
    let mut campaign = json!({ "country": "US" });
    if said.topic % 2 == 1 {
        campaign["size"] = json!("small");
    }
    json!({
        "subject": format!("list {}", said.topic / 2),
        "campaign": campaign,
        "decision": if said.approve { "approve" } else { "reject" },
        "reviewer": format!("user:{}", said.reviewer),
        "id": said.id.map(|id| format!("r{id}")),
        "decided_at": format!("2026-01-{day:02}T00:00:00Z"),
    })
}

impl Run {
    fn review(&mut self) {
        let copied = !self.model.reviews.is_empty() && self.random.below(3) == 0;
        let said = if copied {
            // Someone passes on what was said before, which may be erased by now.
            self.model.reviews[self.random.below(self.model.reviews.len())].said.clone()
        } else {
            Said {
                topic: self.random.below(TOPICS),
                approve: self.random.below(3) == 0,
                reviewer: self.random.below(REVIEWERS),
                id: (self.random.below(2) == 0).then(|| self.random.below(6)),
                decided: self.random.below(28),
            }
        };
        let id = send_review(&self.store, &self.agent, &written(&said));
        self.model.reviews.push(Reviewed { id, said, stored: self.clock, erased: None });
    }

    fn belief_id(topic_number: usize) -> Uuid {
        let any = Said { topic: topic_number, approve: true, reviewer: 0, id: None, decided: 0 };
        topic(&written(&any)).id(&scope(SCOPE))
    }

    fn promote(&mut self) {
        let topic = self.random.below(TOPICS);
        let approve = self.random.below(2) == 0;
        let decision = if approve { Decision::Approve } else { Decision::Reject };
        let number = self.model.policies.len();
        let mut request = Promotion { decision, ..promotion(Self::belief_id(topic)) };
        request.claim.qualifiers = [("number".to_owned(), number.to_string())].into();
        request.value = json!(number);
        let done = self.store.promote(&self.lena, &request, || NOW);
        let [with, against] = [approve, !approve].map(|side| self.model.reviewers(topic, side));
        let exists = !self.model.left(topic).is_empty();
        match done {
            Ok(done) if with > against => {
                let reviews = self.model.sources(topic, approve);
                self.model.policies.push(Policy { number, approval: done.event_id, reviews });
            }
            Err(StoreError::NoMajority) if exists && with <= against => {}
            Err(StoreError::Denied) if !exists => {}
            _ => self.wrong += 1,
        }
    }

    fn erase(&mut self) {
        let chosen: Vec<_> = if self.random.below(16) == 0 {
            // All of one topic, or policies would almost never lose their last review.
            let topic = self.random.below(TOPICS);
            let of = |n: &usize| self.model.reviews[*n].said.topic == topic;
            let all = 0..self.model.reviews.len();
            all.filter(of).chain([0]).collect()
        } else {
            let count = 1 + self.random.below(6);
            (0..count).map(|_| self.random.below(self.model.reviews.len())).collect()
        };
        let ids: Vec<_> = chosen.iter().map(|n| self.model.reviews[*n].id).collect();
        self.store.erase_events(&self.agent, &scope(SCOPE), &ids, || NOW).unwrap();
        for review in chosen {
            self.model.reviews[review].erased.get_or_insert(self.clock);
        }
    }

    fn purge(&self) -> bool {
        let unfinished = self.store.unfinished_erasures().unwrap();
        let mut more = false;
        for unfinished in unfinished {
            more |= self.store.purge_step(unfinished.tenant, unfinished.id).unwrap();
        }
        more
    }

    fn check(&mut self, topics: impl Iterator<Item = usize>) {
        for topic in topics {
            let found = self.store.belief(&self.agent, Self::belief_id(topic), || NOW).unwrap();
            let all = found.iter().flat_map(|belief| belief.votes.iter().map(|vote| vote.event_id));
            self.wrong += usize::from(all.collect::<BTreeSet<_>>() != self.model.left(topic));
            for (approve, decision) in [(true, Decision::Approve), (false, Decision::Reject)] {
                let sources = found.iter().flat_map(|belief| belief.sources(decision)).collect();
                self.wrong += usize::from(self.model.sources(topic, approve) != sources);
                let reviewers = found.as_ref().map_or(0, |belief| belief.reviewers(decision));
                let expected = self.model.reviewers(topic, approve);
                self.wrong += usize::from(usize::try_from(reviewers).unwrap() != expected);
            }
        }
        self.check_policies();
    }

    fn check_policies(&mut self) {
        let supported = self.model.supported();
        // The last ones, since an answer has at most so many claims.
        for policy in self.model.policies.iter().rev().take(20) {
            let question = Question {
                subject: "list vendors".into(),
                predicate: Some("use in payroll campaigns".into()),
                qualifiers: [("number".to_owned(), policy.number.to_string())].into(),
                valid_at: Some(at(50)),
                known_at: None,
                limit: 1,
            };
            let answer = self.store.ask(&self.lena, &scope(POLICIES), &question, || NOW).unwrap();
            let expected = supported.contains(&policy.number);
            self.wrong += usize::from(answer.claims.is_empty() == expected);
            let approval = self.store.event(&self.lena, policy.approval, || NOW).unwrap();
            self.wrong += usize::from(approval.is_some() != expected);
        }
    }
}

fn run(share: u64) -> usize {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let agent = agent(&store);
    let lena = person(&store, &agent);
    let (random, model) = (Random(SEED + share), Model::default());
    let mut run = Run { store, agent, lena, random, model, clock: 0, wrong: 0 };
    for change in 0..CHANGES / SHARES {
        run.clock = change;
        match run.random.below(20) {
            _ if change < 5 => run.review(),
            0..12 => run.review(),
            12..16 => run.promote(),
            _ => run.erase(),
        }
        if run.random.below(4) == 0 {
            run.purge();
        }
        let topic = run.random.below(TOPICS);
        run.check(std::iter::once(topic));
        if change % 25 == 0 {
            run.check(0..TOPICS);
        }
    }
    while run.purge() {}
    assert!(support::erasures::rewrite(&run.store).unwrap());
    // The store must close before it is opened again.
    let Run { store, agent, lena, random, model, clock, wrong } = run;
    drop(store);
    let mut run = Run { store: open(dir.path()), agent, lena, random, model, clock, wrong };
    run.check(0..TOPICS);
    let (kept, all) = (run.model.supported().len(), run.model.policies.len());
    assert!(kept > 10 && all - kept > 10, "{kept} of {all} policies are left");
    run.wrong
}

/// Read by the merge gate as evidence.
fn write_metrics(mismatches: &[usize]) {
    let shares: Vec<Value> =
        mismatches.iter().map(|wrong| json!([CHANGES / SHARES, wrong])).collect();
    let report = json!({
        "metrics": { "model_changes": CHANGES, "model_mismatches": mismatches.iter().sum::<usize>() },
        "model": shares,
    });
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("v08a-metrics.json");
    std::fs::write(path, report.to_string()).unwrap();
}

#[test]
fn v08a_00_five_thousand_changes_match_a_model_that_forgets_nothing() {
    let mismatches: Vec<usize> = std::thread::scope(|threads| {
        // All must have started before the first is waited for.
        #[allow(clippy::needless_collect)]
        let runs: Vec<_> =
            (0..SHARES as u64).map(|share| threads.spawn(move || run(share))).collect();
        runs.into_iter().map(|run| run.join().unwrap()).collect()
    });
    write_metrics(&mismatches);
    assert_eq!(mismatches, [0; SHARES]);
}

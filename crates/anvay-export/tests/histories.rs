//! Compares random stores with what an export and import make of them.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

#[path = "../../anvay-storage/tests/support/mod.rs"]
mod store;
mod support;

use std::fmt::Write;
use std::path::Path;

use anvay_core::{Action, CaptureRequest, Cardinality, Content, Decision, Grant};
use anvay_storage::{FactChange, FactRequest, Identity, Store, StoreError};
use serde_json::json;
use store::erasures::{erase, purge};
use store::facts::{at, correct, fact, scope, span};
use store::reviews::{agent, person, promotion, rejection, review_request, topic, with};
use store::{NOW, SCOPE, grant, open, request};
use support::{CALLERS, Folders, answers_at, contents, give_tokens, records};
use uuid::Uuid;

// These match verification/V12a/workload.toml.
const SEED: u64 = 20_261_228;
const HISTORIES: usize = 200;
/// Threads, each with its share of the histories.
const SHARES: usize = 8;
const STEPS: usize = 60;
const NAMES: [&str; 5] = ["alpha", "beta", "gamma", "delta", "list vendors"];
const REVIEWERS: [&str; 3] = ["user:asha", "user:omar", "user:lena"];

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

    fn time(&mut self, limit: usize) -> i64 {
        i64::try_from(self.below(limit)).unwrap()
    }
}

#[derive(Default)]
struct Counts {
    differing: usize,
    erased: usize,
    /// Of these there must have been enough to prove something.
    corrections: usize,
    policies: usize,
    erasures: usize,
    /// The numbers of each history, in the order that `verify.py` expects.
    rows: Vec<[usize; 5]>,
}

impl Counts {
    fn add(&mut self, one: &Self) {
        self.differing += one.differing;
        self.erased += one.erased;
        self.corrections += one.corrections;
        self.policies += one.policies;
        self.erasures += one.erasures;
        self.rows.push([one.corrections, one.policies, one.erasures, one.differing, one.erased]);
    }
}

struct Source {
    store: Store,
    agent: Identity,
    lena: Identity,
    /// Each with its requests, and whether it is erased.
    events: Vec<(Uuid, CaptureRequest, bool)>,
    now: i64,
}

/// A word that only the event with this number has.
fn word(number: usize) -> String {
    format!("q{number:03}z")
}

impl Source {
    fn capture(&mut self, request: CaptureRequest) {
        let now = self.now;
        let id = self.store.capture(&self.agent, &request, || at(now)).unwrap().event_id;
        self.events.push((id, request, false));
    }

    fn note(&mut self, random: &mut Random) {
        let word = word(self.events.len());
        let labels = vec![format!("run:{}", 6 + random.below(3)), "other".to_owned()];
        self.capture(CaptureRequest {
            content: Content::Text { text: format!("Review {word}") },
            labels,
            idempotency_key: (random.below(3) > 0).then(|| format!("key {}", self.events.len())),
            ..request("")
        });
    }

    fn review(&mut self, random: &mut Random) {
        let decision = ["approve", "reject", "reject"][random.below(3)];
        let mut changes = json!({
            "reviewer": REVIEWERS[random.below(3)],
            "decision": decision,
            "decided_at": format!("2026-01-{:02}T00:00:00Z", 1 + random.below(20)),
            "reason": word(self.events.len()),
        });
        if random.below(2) == 0 {
            changes["id"] = json!(format!("thread {}", random.below(3)));
        }
        if random.below(4) == 0 {
            changes["subject"] = json!("fairs");
        }
        self.capture(review_request(&with(rejection(), changes), None));
    }

    fn live(&self) -> Vec<usize> {
        (0..self.events.len()).filter(|at| !self.events[*at].2).collect()
    }

    /// Records or corrects a fact that rests on up to two events. Many are refused, which is
    /// as good as any other answer.
    fn tell(&self, random: &mut Random, counts: &mut Counts) {
        let live = self.live();
        let mut sources = Vec::new();
        for _ in 0..random.below(3).min(live.len()) {
            sources.push(live[random.below(live.len())]);
        }
        let named = sources.first().map_or_else(|| "nobody".to_owned(), |first| word(*first));
        // A value may only say what all of its sources do.
        let named = if sources.len() == 1 { named } else { format!("v{}", random.below(4)) };
        let name = NAMES[random.below(4)];
        let from = random.time(80);
        let valid = span(from, from + 1 + random.time(60));
        let change = if random.below(2) == 0 {
            let cardinality = [Cardinality::One, Cardinality::Many][random.below(2)];
            let verified = random.below(4) > 0;
            FactChange::Record { value: json!(named), valid, verified, cardinality }
        } else {
            let value = (random.below(4) > 0).then(|| json!(named));
            correct(value, valid, 1).change
        };
        let is_correction = matches!(change, FactChange::Correct { .. });
        let mut request = FactRequest {
            sources: sources.iter().map(|at| self.events[*at].0).collect(),
            idempotency_key: (random.below(2) == 0).then(|| format!("fact {}", self.now)),
            ..fact(change)
        };
        name.clone_into(&mut request.claim.subject);
        let now = self.now;
        let mut done = self.store.change_fact(&self.agent, &request, || at(now));
        if let (
            Err(StoreError::FactChanged { revision: now_at }),
            FactChange::Correct { based_on, .. },
        ) = (&done, &mut request.change)
            && *now_at > 0
        {
            *based_on = *now_at;
            done = self.store.change_fact(&self.agent, &request, || at(now));
        }
        counts.corrections += usize::from(is_correction && done.is_ok());
    }

    fn erase(&mut self, random: &mut Random, counts: &mut Counts) {
        let live = self.live();
        let some: Vec<_> = live.iter().filter(|_| random.below(5) == 0).copied().collect();
        if some.is_empty() {
            return;
        }
        let ids: Vec<_> = some.iter().map(|at| self.events[*at].0).collect();
        erase(&self.store, &self.agent, &ids);
        for at in some {
            self.events[at].2 = true;
        }
        counts.erasures += 1;
        if random.below(2) == 0 {
            purge(&self.store);
        }
    }

    fn step(&mut self, random: &mut Random, counts: &mut Counts) {
        self.now += random.time(400);
        match random.below(12) {
            0..=2 => self.note(random),
            3 | 4 => self.review(random),
            5..=8 => self.tell(random, counts),
            9 => {
                let lesson = topic(&rejection()).id(&scope(SCOPE));
                let decision = [Decision::Reject, Decision::Approve][random.below(2)];
                let value = json!(format!("v{}", random.below(2)));
                let promotion = anvay_storage::Promotion {
                    decision,
                    value,
                    cardinality: Cardinality::Many,
                    ..promotion(lesson)
                };
                let done = self.store.promote(&self.lena, &promotion, || at(self.now));
                counts.policies += usize::from(done.is_ok());
            }
            10 => self.erase(random, counts),
            _ => {
                let actions = [Action::Operate, Action::Promote, Action::Capture];
                let expires_at = (random.below(2) == 0).then(|| at(random.time(2_000)));
                let revoked = random.below(2) == 0;
                let name = ["agent:two", "user:lena"][random.below(2)];
                let grant = grant(name, SCOPE, actions[random.below(3)]);
                let grant = Grant { expires_at, revoked, ..grant };
                self.store.put_grant(self.agent.tenant(), &grant).unwrap();
            }
        }
    }

    /// How a repeated request of each event with a key is answered.
    fn repeated(&self, store: &Store, caller: &Identity) -> String {
        let mut text = String::new();
        for (id, request, _) in &self.events {
            if request.idempotency_key.is_some() {
                let answer = match store.capture(caller, request, || NOW) {
                    Ok(done) => format!("{} {}", done.event_id, done.replayed),
                    Err(StoreError::Erased) => "erased".to_owned(),
                    Err(other) => format!("{other:?}"),
                };
                writeln!(text, "{id}: {answer}").unwrap();
            }
        }
        text
    }
}

fn history(seed: u64, counts: &mut Counts) {
    let (folders, mut random) = (Folders::new(), Random(seed));
    let store = open(&folders.at("data"));
    let agent = agent(&store);
    let lena = person(&store, &agent);
    let mut source = Source { store, agent, lena, events: Vec::new(), now: 1_000 };
    for _ in 0..STEPS {
        source.step(&mut random, counts);
    }
    // The first change, the last one, and some between.
    let last = source.now + 1;
    let known: Vec<_> = (0..=10).map(|at| Some(last * at / 10)).chain([None]).collect();
    // Before the export, which purges what is only hidden.
    let callers = [source.agent.clone(), source.lena.clone()];
    let hidden = answers_at(&source.store, &callers, &[], &[]);
    folders.export(&source.store);
    let expected = answers_at(&source.store, &callers, &NAMES, &known);
    let done = folders.import("new").unwrap();
    let store = open(&folders.at("new"));
    let new = give_tokens(&store, done.tenant, CALLERS);
    let found = answers_at(&store, &new, &NAMES, &known);
    let differ = found.lines().zip(expected.lines()).filter(|(found, expected)| found != expected);
    counts.differing += differ.count() + found.lines().count().abs_diff(expected.lines().count());
    let texts = |text: &str| text.matches("Review q").count();
    counts.differing += usize::from(texts(&hidden) != texts(&found));
    let again = [(&source.store, &callers[0]), (&store, &new[0])];
    let [before, after] = again.map(|(store, caller)| source.repeated(store, caller));
    counts.differing += usize::from(before != after);
    let files = contents(&folders.at("export"));
    let files: Vec<_> = files.values().map(|file| String::from_utf8_lossy(file)).collect();
    for (number, _) in source.events.iter().enumerate().filter(|(_, event)| event.2) {
        let word = word(number);
        counts.erased += usize::from(found.contains(&word));
        counts.erased += files.iter().filter(|file| file.contains(&word)).count();
    }
    anvay_export::export(&store, None, &folders.at("second"), NOW).unwrap();
    let same = records(&folders.at("second")) == records(&folders.at("export"));
    counts.differing += usize::from(!same);
}

fn share(share: usize) -> Counts {
    let mut all = Counts::default();
    for at in (share..HISTORIES).step_by(SHARES) {
        let mut one = Counts::default();
        history(SEED + at as u64, &mut one);
        all.add(&one);
    }
    all
}

#[test]
fn v12a_00_imported_histories_answer_like_their_source() {
    let shares: Vec<Counts> = std::thread::scope(|threads| {
        // All must have started before the first is waited for.
        #[allow(clippy::needless_collect)]
        let runs: Vec<_> = (0..SHARES).map(|at| threads.spawn(move || share(at))).collect();
        runs.into_iter().map(|run| run.join().unwrap()).collect()
    });
    let sum = |of: fn(&Counts) -> usize| shares.iter().map(of).sum::<usize>();
    let (differing, erased) = (sum(|counts| counts.differing), sum(|counts| counts.erased));
    let corrections = sum(|counts| counts.corrections);
    let (policies, erasures) = (sum(|counts| counts.policies), sum(|counts| counts.erasures));
    // Read by the merge gate as evidence.
    let rows: Vec<_> = shares.iter().flat_map(|counts| &counts.rows).collect();
    let report = json!({ "histories": rows, "metrics": {
        "histories": HISTORIES,
        "history_mismatches": differing,
        "history_erased_returned": erased,
        "history_corrections": corrections,
        "history_policies": policies,
        "history_erasures": erasures,
    }});
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("v12a-metrics.json");
    std::fs::write(path, report.to_string()).unwrap();
    assert_eq!((differing, erased), (0, 0));
    assert!(
        corrections >= HISTORIES && policies >= HISTORIES && erasures >= HISTORIES,
        "{}",
        report["metrics"]
    );
}

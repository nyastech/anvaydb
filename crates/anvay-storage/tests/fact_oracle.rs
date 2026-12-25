//! Compares facts with an oracle that keeps no intervals. For each question it
//! goes through all changes from the start.
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

mod support;

use std::collections::BTreeSet;
use std::path::Path;

use anvay_core::{Action, Cardinality, Claim, Correction, ScopePath, Span, Timestamp};
use anvay_storage::{FactChange, FactRequest, Identity, Question, Store, StoreError};
use serde_json::{Value, json};
use support::{SCOPE, grant, login, open, tenant_with_access};

// These match verification/V07/workload.toml.
const SEED: u64 = 20_261_226;
const CHANGES: usize = 10_000;
/// Independent stores, each with its share of the changes.
const SHARES: usize = 8;
/// Before 1970, and passes it on the way.
const START: i64 = -1_000;
/// In each store.
const CLAIMS: i64 = 25;

/// `SplitMix64`: small, seeded and stable across platforms.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: i64) -> i64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        i64::try_from((z ^ (z >> 31)) % u64::try_from(limit).unwrap()).unwrap()
    }
}

/// An unverified value that no verified answer may show.
fn guess(index: usize, value: i64, start: i64) -> FactRequest {
    let start = Timestamp::from_micros(start);
    let change = FactChange::Record {
        value: json!(value),
        valid: Span { from: start, to: None },
        verified: false,
        cardinality: Cardinality::One,
    };
    FactRequest { change, ..request(index, false, &Step::NONE, 1) }
}

/// What a change asked for, in the oracle's own terms.
#[derive(Clone)]
struct Step {
    /// `None` withdraws.
    value: Option<i64>,
    start: i64,
    end: Option<i64>,
    correction: bool,
    replaces: Option<i64>,
}

impl Step {
    const NONE: Self = Self { value: None, start: 0, end: None, correction: true, replaces: None };

    fn covers(&self, moment: i64) -> bool {
        moment >= self.start && self.end.is_none_or(|end| moment < end)
    }
}

#[derive(Default)]
struct Oracle {
    /// Successful changes, with when each became known.
    steps: Vec<(i64, Step)>,
    /// When the claim last changed in any way.
    changed: Option<i64>,
    /// Unverified values with their starts, and since when and until when each is
    /// known.
    guesses: Vec<(i64, i64, i64, i64)>,
}

impl Oracle {
    /// When a change becomes known that arrives at `clock`.
    fn known_from(&mut self, clock: i64) -> i64 {
        let next = self.changed.map_or(clock, |changed| clock.max(changed + 1));
        self.changed = Some(next);
        next
    }
}

impl Oracle {
    /// Goes through every change known by then that covers the moment.
    fn values(&self, many: bool, valid_at: i64, known_at: i64) -> BTreeSet<i64> {
        let mut held = BTreeSet::new();
        for (known, step) in &self.steps {
            if *known > known_at || !step.covers(valid_at) {
                continue;
            }
            if let Some(replaced) = step.replaces {
                held.remove(&replaced);
            } else if step.correction && !many {
                held.clear();
            }
            held.extend(step.value);
        }
        held
    }

    /// A repetition takes the place of what was said before.
    fn guess(&mut self, value: i64, start: i64, now: i64) {
        for (said, since, _, until) in &mut self.guesses {
            if (*said, *since, *until) == (value, start, i64::MAX) {
                *until = now;
            }
        }
        self.guesses.push((value, start, now, i64::MAX));
    }

    fn guessed(&self, valid_at: i64, known_at: i64) -> Vec<i64> {
        let holds = |(_, start, from, until): &&(i64, i64, i64, i64)| {
            valid_at >= *start && known_at >= *from && known_at < *until
        };
        let mut values: Vec<_> = self.guesses.iter().filter(holds).map(|guess| guess.0).collect();
        values.sort_unstable();
        values
    }

    /// Every moment at which an answer can change, within a step's span.
    fn moments(&self, step: &Step) -> Vec<i64> {
        let edges = self.steps.iter().flat_map(|(_, old)| [Some(old.start), old.end]);
        edges.flatten().chain([step.start]).filter(|moment| step.covers(*moment)).collect()
    }

    fn accepts(&self, many: bool, step: &Step) -> bool {
        let held = |moment| self.values(many, moment, i64::MAX);
        let moments = self.moments(step);
        if !step.correction {
            let free = |values: BTreeSet<i64>| {
                if many { !values.contains(&step.value.unwrap()) } else { values.is_empty() }
            };
            return moments.into_iter().all(|moment| free(held(moment)));
        }
        if self.steps.is_empty() {
            return false;
        }
        match step.replaces {
            Some(replaced) => moments.into_iter().any(|moment| held(moment).contains(&replaced)),
            None => step.value.is_some() || moments.into_iter().any(|m| !held(m).is_empty()),
        }
    }
}

fn step(random: &mut Random, many: bool) -> Step {
    let start = random.below(60) - 10;
    let end = (random.below(4) != 0).then(|| start + 1 + random.below(20));
    let correction = random.below(3) != 0;
    let withdraws = correction && random.below(4) == 0;
    let value = (!withdraws).then(|| random.below(4));
    let replaces = (correction && many).then(|| random.below(4));
    Step { value, start, end, correction, replaces }
}

fn claim(index: usize) -> Claim {
    Claim {
        subject: format!("campaign {index}"),
        predicate: "budget".into(),
        qualifiers: [("year".to_owned(), "2026".to_owned())].into(),
    }
}

fn request(index: usize, many: bool, step: &Step, based_on: u64) -> FactRequest {
    let time = Timestamp::from_micros;
    let valid = Span { from: time(step.start), to: step.end.map(time) };
    let (value, replaces) = (step.value.map(|v| json!(v)), step.replaces.map(|v| json!(v)));
    let change = if step.correction {
        FactChange::Correct { correction: Correction { value, valid, replaces }, based_on }
    } else {
        let cardinality = if many { Cardinality::Many } else { Cardinality::One };
        FactChange::Record { value: value.unwrap(), valid, verified: true, cardinality }
    };
    FactRequest {
        scope: ScopePath::parse(SCOPE).unwrap(),
        claim: claim(index),
        change,
        sources: vec![],
        reason: None,
        idempotency_key: None,
    }
}

/// The verified and the unverified values.
fn answers(
    store: &Store, caller: &Identity, index: usize, valid: i64, known: i64,
) -> [Vec<i64>; 2] {
    let question = Question {
        subject: claim(index).subject,
        predicate: None,
        qualifiers: [].into(),
        valid_at: Some(Timestamp::from_micros(valid)),
        known_at: Some(Timestamp::from_micros(known)),
        limit: 10,
    };
    let scope = ScopePath::parse(SCOPE).unwrap();
    let answer = store.ask(caller, &scope, &question, || support::NOW).unwrap();
    let versions: Vec<_> = answer.claims.into_iter().flat_map(|claim| claim.versions).collect();
    [true, false].map(|verified| {
        let wanted = versions.iter().filter(|version| version.verified == verified);
        let mut values: Vec<_> = wanted.map(|v| Value::as_i64(&v.value).unwrap()).collect();
        values.sort_unstable();
        values
    })
}

/// Both sides of every edge that the step made or could have made.
fn check(
    store: &Store, caller: &Identity, index: usize, oracle: &Oracle, step: &Step,
) -> (usize, usize) {
    let many = index % 4 == 3;
    let known = oracle.steps.last().map_or(START, |(known, _)| *known);
    let earlier = oracle.steps.get(oracle.steps.len() / 2).map_or(START, |(known, _)| *known);
    let (mut asked, mut wrong) = (0, 0);
    for edge in [Some(step.start), step.end].into_iter().flatten() {
        for valid in [edge - 1, edge] {
            for known in [known - 1, known, known + 1, earlier - 1, earlier] {
                let verified = oracle.values(many, valid, known).into_iter().collect();
                let expected = [verified, oracle.guessed(valid, known)];
                asked += 1;
                wrong += usize::from(answers(store, caller, index, valid, known) != expected);
            }
        }
    }
    (asked, wrong)
}

/// A change: whether the oracle and the store accepted it, and how many questions
/// were asked after it and answered wrongly.
type Change = (bool, bool, usize, usize);

/// Makes an unverified change.
fn say(
    store: &Store, caller: &Identity, random: &mut Random, index: usize, oracle: &mut Oracle,
    clock: i64,
) {
    // So few that they are often repeated.
    let (value, start) = (100 + random.below(3), random.below(3) * 10);
    let sent = guess(index, value, start);
    let recorded = store.change_fact(caller, &sent, || Timestamp::from_micros(clock));
    let now = oracle.known_from(clock);
    assert_eq!(recorded.unwrap().recorded_at.as_micros(), now);
    oracle.guess(value, start, now);
}

/// Makes changes in a store of its own.
fn run(share: u64) -> Vec<Change> {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let tenant = tenant_with_access(&store, "t");
    for action in [Action::Recall, Action::Assert, Action::Decide] {
        store.put_grant(tenant, &grant("agent:one", SCOPE, action)).unwrap();
    }
    let caller = login(&store, "t");
    let mut random = Random(SEED + share);
    let mut oracles: Vec<Oracle> = (0..CLAIMS).map(|_| Oracle::default()).collect();
    let (mut changes, mut clock) = (Vec::new(), START);
    for _ in 0..CHANGES / SHARES {
        let index = usize::try_from(random.below(CLAIMS)).unwrap();
        let many = index % 4 == 3;
        let step = step(&mut random, many);
        // Sometimes set back.
        clock += random.below(12) - 3;
        let oracle = &mut oracles[index];
        if random.below(3) == 0 {
            say(&store, &caller, &mut random, index, oracle, clock);
        }
        let based_on = u64::try_from(oracle.steps.len()).unwrap();
        let sent = request(index, many, &step, based_on);
        let result = store.change_fact(&caller, &sent, || Timestamp::from_micros(clock));
        let (expected, accepted) = (oracle.accepts(many, &step), result.is_ok());
        let mut mistimed = 0;
        match result {
            Ok(recorded) => {
                let expected = oracle.known_from(clock);
                mistimed = usize::from(recorded.recorded_at.as_micros() != expected);
                oracle.steps.push((expected, step.clone()));
            }
            // A value that is in the way, or nothing that could be replaced.
            Err(StoreError::FactConflict { .. }) if !step.correction => {}
            Err(StoreError::Invalid(_)) if step.correction => {}
            Err(error) => panic!("{error}"),
        }
        let (asked, wrong) = check(&store, &caller, index, &oracles[index], &step);
        changes.push((expected, accepted, asked, wrong + mistimed));
    }
    changes
}

/// Read by the merge gate as evidence.
fn write_metrics(changes: &[Change]) -> usize {
    let wrong = |(expected, accepted, _, wrong): &Change| usize::from(expected != accepted) + wrong;
    let mismatches = changes.iter().map(wrong).sum();
    let report = json!({
        "metrics": { "oracle_changes": changes.len(), "oracle_mismatches": mismatches },
        "oracle": changes,
    });
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("v07-metrics.json");
    std::fs::write(path, report.to_string()).unwrap();
    mismatches
}

#[test]
fn v07_00_ten_thousand_changes_match_an_oracle_without_intervals() {
    // Claims do not affect each other, so the shares can run side by side.
    let changes: Vec<Change> = std::thread::scope(|threads| {
        // All must have started before the first is waited for.
        #[allow(clippy::needless_collect)]
        let runs: Vec<_> =
            (0..SHARES as u64).map(|share| threads.spawn(move || run(share))).collect();
        runs.into_iter().flat_map(|run| run.join().unwrap()).collect()
    });
    assert_eq!((write_metrics(&changes), changes.len()), (0, CHANGES));
    // Or the test would say little.
    let refused = changes.iter().filter(|change| !change.0).count();
    assert!((CHANGES / 10..CHANGES * 9 / 10).contains(&refused), "{refused}");
}

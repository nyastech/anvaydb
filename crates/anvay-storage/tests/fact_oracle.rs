//! Compares facts with an oracle that keeps no intervals. For each question it
//! goes through all changes from the start.
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

mod support;

use std::collections::BTreeSet;

use anvay_core::{Action, Cardinality, Claim, Correction, ScopePath, Span, Timestamp};
use anvay_storage::{FactChange, FactRequest, Identity, Question, Store, StoreError};
use serde_json::{Value, json};
use support::{SCOPE, grant, login, open, tenant_with_access};

// These match verification/V07/workload.toml.
const SEED: u64 = 20_261_226;
const CHANGES: usize = 10_000;
/// Independent stores, each with its share of the changes.
const SHARES: usize = 8;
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
    fn covers(&self, moment: i64) -> bool {
        moment >= self.start && self.end.is_none_or(|end| moment < end)
    }
}

#[derive(Default)]
struct Oracle {
    /// Successful changes, with when each became known.
    steps: Vec<(i64, Step)>,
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

fn answers(store: &Store, caller: &Identity, index: usize, valid: i64, known: i64) -> Vec<i64> {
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
    let versions = answer.claims.into_iter().flat_map(|claim| claim.versions);
    let mut values: Vec<_> = versions.map(|v| Value::as_i64(&v.value).unwrap()).collect();
    values.sort_unstable();
    values
}

/// Both sides of every edge that the step made or could have made.
fn check(store: &Store, caller: &Identity, index: usize, oracle: &Oracle, step: &Step) -> usize {
    let many = index % 4 == 3;
    let known = oracle.steps.last().map_or(0, |(known, _)| *known);
    let earlier = oracle.steps.get(oracle.steps.len() / 2).map_or(0, |(known, _)| *known);
    let mut mismatches = 0;
    for edge in [Some(step.start), step.end].into_iter().flatten() {
        for valid in [edge - 1, edge] {
            for known in [known - 1, known, known + 1, earlier - 1, earlier] {
                let expected: Vec<_> = oracle.values(many, valid, known).into_iter().collect();
                mismatches += usize::from(answers(store, caller, index, valid, known) != expected);
            }
        }
    }
    mismatches
}

/// Makes changes in a store of its own. Returns how many were refused, and how
/// many answers or decisions were wrong.
fn run(share: u64) -> (usize, usize) {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let tenant = tenant_with_access(&store, "t");
    for action in [Action::Recall, Action::Decide] {
        store.put_grant(tenant, &grant("agent:one", SCOPE, action)).unwrap();
    }
    let caller = login(&store, "t");
    let mut random = Random(SEED + share);
    let mut oracles: Vec<Oracle> = (0..CLAIMS).map(|_| Oracle::default()).collect();
    let (mut mismatches, mut refused, mut clock) = (0, 0, 1_000);
    for _ in 0..CHANGES / SHARES {
        let index = usize::try_from(random.below(CLAIMS)).unwrap();
        let many = index % 4 == 3;
        let step = step(&mut random, many);
        // Sometimes set back.
        clock += random.below(12) - 3;
        let oracle = &mut oracles[index];
        let based_on = u64::try_from(oracle.steps.len()).unwrap();
        let sent = request(index, many, &step, based_on);
        let result = store.change_fact(&caller, &sent, || Timestamp::from_micros(clock));
        mismatches += usize::from(result.is_ok() != oracle.accepts(many, &step));
        match result {
            Ok(recorded) => {
                let last = oracle.steps.last().map_or(i64::MIN, |(known, _)| *known);
                let expected = clock.max(last.saturating_add(1));
                mismatches += usize::from(recorded.recorded_at.as_micros() != expected);
                oracle.steps.push((expected, step.clone()));
            }
            Err(
                StoreError::FactConflict { .. }
                | StoreError::FactChanged { .. }
                | StoreError::Invalid(_),
            ) => refused += 1,
            Err(error) => panic!("{error}"),
        }
        mismatches += check(&store, &caller, index, &oracles[index], &step);
    }
    (refused, mismatches)
}

#[test]
fn v07_10000_changes_match_an_oracle_without_intervals() {
    // Claims do not affect each other, so the shares can run side by side.
    let totals = std::thread::scope(|threads| {
        // All must have started before the first is waited for.
        #[allow(clippy::needless_collect)]
        let runs: Vec<_> =
            (0..SHARES as u64).map(|share| threads.spawn(move || run(share))).collect();
        runs.into_iter().map(|run| run.join().unwrap()).fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1))
    });
    let (refused, mismatches) = totals;
    assert_eq!(mismatches, 0);
    // Or the test would say little.
    assert!((1_000..9_000).contains(&refused), "{refused}");
}

//! Compares captures, facts and erasures with a model that keeps no intervals and
//! deletes nothing. It decides each time from all that ever happened.
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

mod support;

use std::path::Path;

use anvay_core::{Action, CaptureRequest, Content, Correction, Span};
use anvay_storage::{FactChange, FactRequest, Identity, Question, Store, StoreError};
use serde_json::{Value, json};
use support::facts::{at, decider, record, scope};
use support::{NOW, SCOPE, grant, open, request};
use uuid::Uuid;

// These match verification/V10a/workload.toml.
const SEED: u64 = 20_261_227;
const CHANGES: usize = 5_000;
/// Independent stores, each with its share of the changes.
const SHARES: usize = 4;
const CLAIMS: usize = 12;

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

/// A successful change of a claim.
struct Step {
    known: i64,
    /// `None` withdraws.
    value: Option<usize>,
    start: i64,
    end: Option<i64>,
    /// Positions of events.
    sources: Vec<usize>,
}

struct Captured {
    id: Uuid,
    text: String,
    erased: bool,
}

#[derive(Default)]
struct Model {
    events: Vec<Captured>,
    claims: Vec<Vec<Step>>,
}

const fn covers(start: i64, end: Option<i64>, moment: i64) -> bool {
    moment >= start
        && match end {
            Some(end) => moment < end,
            None => true,
        }
}

impl Model {
    /// The latest change that covers the moment decides, even if it is erased.
    fn value(&self, claim: usize, valid: i64, known: i64) -> Option<usize> {
        let mut steps = self.claims[claim].iter();
        let last = steps.rfind(|s| s.known <= known && covers(s.start, s.end, valid))?;
        let erased = |source: &usize| self.events[*source].erased;
        let unsupported = !last.sources.is_empty() && last.sources.iter().all(erased);
        last.value.filter(|_| !unsupported)
    }

    /// Whether the claim has a value now anywhere in the span.
    fn has_any(&self, claim: usize, start: i64, end: Option<i64>) -> bool {
        let edges = self.claims[claim].iter().flat_map(|step| [Some(step.start), step.end]);
        let mut moments = edges.flatten().chain([start]).filter(|at| covers(start, end, *at));
        moments.any(|moment| self.value(claim, moment, i64::MAX).is_some())
    }
}

struct Run {
    store: Store,
    caller: Identity,
    random: Random,
    model: Model,
    clock: i64,
    wrong: usize,
}

fn of_claim(claim: usize, mut request: FactRequest) -> FactRequest {
    request.claim.subject = format!("campaign {claim}");
    request
}

impl Run {
    fn capture(&mut self) {
        let text = format!("event {}", self.model.events.len());
        let content = Content::Text { text: text.clone() };
        let request =
            CaptureRequest { content, idempotency_key: Some(text.clone()), ..request("") };
        let id = self.store.capture(&self.caller, &request, || NOW).unwrap().event_id;
        self.model.events.push(Captured { id, text, erased: false });
    }

    fn change(&mut self) {
        let claim = self.random.below(CLAIMS);
        let live = |(_, event): &(usize, &Captured)| !event.erased;
        let live: Vec<usize> =
            self.model.events.iter().enumerate().filter(live).map(|(n, _)| n).collect();
        let count = self.random.below(3).min(live.len());
        let sources: Vec<_> = (0..count).map(|_| live[self.random.below(live.len())]).collect();
        let start = self.random.time(40);
        let end = (self.random.below(3) != 0).then(|| start + 1 + self.random.time(15));
        let correction = self.random.below(3) != 0;
        let value = (!correction || self.random.below(4) != 0).then(|| self.random.below(1_000));
        let valid = Span { from: at(start), to: end.map(at) };
        let (stored, any) = (value.map(|v| json!(v)), self.model.has_any(claim, start, end));
        self.clock += self.random.time(12) - 3;
        let (change, expected) = if correction {
            let based_on = self.revision(claim, valid);
            // Without a revision there is nothing to correct, and so no value either.
            self.wrong += usize::from(based_on == 0 && any);
            let correction = Correction { value: stored, valid, replaces: None };
            let expected = based_on > 0 && (value.is_some() || any);
            (FactChange::Correct { correction, based_on: based_on.max(1) }, expected)
        } else {
            (record(stored.unwrap(), valid).change, !any)
        };
        let mut request = of_claim(claim, support::facts::fact(change));
        request.sources = sources.iter().map(|source| self.model.events[*source].id).collect();
        let done = self.store.change_fact(&self.caller, &request, || at(self.clock));
        self.wrong += usize::from(done.is_ok() != expected);
        match done {
            Ok(done) => {
                let known = done.recorded_at.as_micros();
                self.model.claims[claim].push(Step { known, value, start, end, sources });
            }
            Err(
                StoreError::FactConflict { .. }
                | StoreError::Invalid(_)
                | StoreError::FactChanged { revision: 0 },
            ) => {}
            Err(error) => panic!("{error}"),
        }
    }

    /// An impossible correction tells the present revision.
    fn revision(&self, claim: usize, valid: Span) -> u64 {
        let request = support::facts::correct(Some(json!(1)), valid, u64::MAX);
        match self.store.change_fact(&self.caller, &of_claim(claim, request), || NOW) {
            Err(StoreError::FactChanged { revision }) => revision,
            other => panic!("{other:?}"),
        }
    }

    fn erase(&mut self) {
        let count = 1 + self.random.below(8);
        let chosen: Vec<_> =
            (0..count).map(|_| self.random.below(self.model.events.len())).collect();
        let ids: Vec<_> = chosen.iter().map(|n| self.model.events[*n].id).collect();
        self.store.erase_events(&self.caller, &scope(SCOPE), &ids, || NOW).unwrap();
        for event in chosen {
            self.model.events[event].erased = true;
        }
    }

    /// Goes some steps further with what is hidden.
    fn purge(&self) {
        for unfinished in self.store.unfinished_erasures().unwrap() {
            self.store.purge_step(unfinished.tenant, unfinished.id).unwrap();
        }
    }

    /// Asks about `most` moments, chosen at random from both sides of every change.
    fn check_claim(&mut self, claim: usize, most: usize) {
        let known = self.model.claims[claim].iter().map(|step| step.known);
        let mut edges: Vec<_> = known.flat_map(|known| [known - 1, known]).collect();
        while edges.len() > most {
            edges.swap_remove(self.random.below(edges.len()));
        }
        for known in edges.into_iter().chain([i64::from(i32::MAX)]) {
            let valid = self.random.time(60);
            let question = Question {
                subject: format!("campaign {claim}"),
                predicate: Some("budget".into()),
                qualifiers: [].into(),
                valid_at: Some(at(valid)),
                known_at: Some(at(known)),
                limit: 10,
            };
            let answer = self.store.ask(&self.caller, &scope(SCOPE), &question, || NOW).unwrap();
            let versions = answer.claims.into_iter().flat_map(|claim| claim.versions);
            let values: Vec<_> = versions.map(|version| version.value).collect();
            let expected = self.model.value(claim, valid, known).map(|value| json!(value));
            self.wrong += usize::from(values != expected.into_iter().collect::<Vec<_>>());
        }
    }

    fn check_events(&mut self) {
        for Captured { id, text, erased } in &self.model.events {
            let found = self.store.event(&self.caller, *id, || NOW).unwrap();
            let content = found.map(|event| event.request.content);
            let expected = (!erased).then(|| Content::Text { text: text.clone() });
            self.wrong += usize::from(content != expected);
        }
    }
}

fn run(share: u64) -> usize {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let caller = decider(&store, "t");
    store.put_grant(caller.tenant(), &grant("agent:one", SCOPE, Action::Erase)).unwrap();
    let model = Model { events: vec![], claims: (0..CLAIMS).map(|_| vec![]).collect() };
    let random = Random(SEED + share);
    let mut run = Run { store, caller, random, model, clock: 0, wrong: 0 };
    for change in 0..CHANGES / SHARES {
        match run.random.below(20) {
            _ if change < 5 => run.capture(),
            0..7 => run.capture(),
            7..17 => run.change(),
            _ => run.erase(),
        }
        if run.random.below(4) == 0 {
            run.purge();
        }
        let claim = run.random.below(CLAIMS);
        run.check_claim(claim, 12);
        if change % 50 == 0 {
            run.check_events();
        }
    }
    // Once more with everything purged and rewritten.
    while run
        .store
        .unfinished_erasures()
        .unwrap()
        .iter()
        .any(|unfinished| run.store.purge_step(unfinished.tenant, unfinished.id).unwrap())
    {}
    assert!(run.store.rewrite_files(&run.store.unfinished_erasures().unwrap()).unwrap());
    // The store must close before it is opened again.
    let Run { store, caller, random, model, clock, wrong } = run;
    drop(store);
    let mut run = Run { store: open(dir.path()), caller, random, model, clock, wrong };
    (0..CLAIMS).for_each(|claim| run.check_claim(claim, usize::MAX));
    run.check_events();
    let erased = run.model.events.iter().filter(|event| event.erased).count();
    assert!(erased > run.model.events.len() / 4, "{erased}");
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
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("v10a-metrics.json");
    std::fs::write(path, report.to_string()).unwrap();
}

#[test]
fn v10a_21_five_thousand_changes_match_a_model_that_deletes_nothing() {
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

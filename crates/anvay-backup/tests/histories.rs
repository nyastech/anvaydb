//! Compares restored stores with a model that knows all that ever happened.
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

#[path = "../../anvay-storage/tests/support/mod.rs"]
mod store;
mod support;

use std::path::Path;

use anvay_backup::{Wanted, restore};
use anvay_core::Action;
use anvay_export::{export, import};
use anvay_storage::{FactRequest, Question, Store};
use serde_json::json;
use store::erasures::{from, purge};
use store::facts::{ALWAYS, record, scope};
use store::{NOW, SCOPE};
use support::{BUCKETS, Disks, Shop};
use uuid::Uuid;

// These match verification/V10b/workload.toml.
const SEED: u64 = 20_261_227;
const HISTORIES: usize = if BUCKETS { 50 } else { 200 };
/// Threads, each with its share of the histories.
const SHARES: usize = 4;
const STEPS: usize = 40;
const ACTIONS: [Action; 3] = [Action::Operate, Action::Promote, Action::Assert];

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

struct Captured {
    id: Uuid,
    erased: bool,
}

/// A fact, by the position of its only source.
struct Told {
    source: usize,
}

/// All that happened. What is lost with the disk is told by the lengths at the checkpoint.
#[derive(Default)]
struct Model {
    events: Vec<Captured>,
    facts: Vec<Told>,
    /// Tokens, and whether each still works.
    tokens: Vec<(String, bool)>,
    allowed: [bool; 3],
}

#[derive(Clone, Copy, Default)]
struct Lengths {
    events: usize,
    facts: usize,
}

#[derive(Default)]
struct Wrong {
    other: usize,
    erased: usize,
    access: usize,
    /// Erasures and withdrawals after the checkpoint.
    after: usize,
    /// Histories whose restore applied less than that, or nothing, which prove nothing.
    without: usize,
}

impl Wrong {
    /// Counts what came after the checkpoint of one history, and whether the restore had to
    /// apply at least that.
    fn count(&mut self, after: usize, applied: u64) {
        self.after += after;
        self.without += usize::from(after == 0 || applied < after as u64);
    }
}

fn subject(fact: usize) -> String {
    format!("campaign {fact}")
}

impl Model {
    /// One random change of the store and of the model. Returns whether it takes something away.
    fn step(&mut self, shop: &Shop, random: &mut Random) -> bool {
        match random.below(8) {
            0..=2 => {
                let id = shop.capture(&format!("review {}", self.events.len()));
                self.events.push(Captured { id, erased: false });
            }
            3 => self.tell(shop, random),
            4 => return self.erase(shop, random),
            5 => {
                let token = format!("token-{}", self.tokens.len());
                let actor = shop.caller.principal();
                shop.store.add_credential(shop.caller.tenant(), actor, &token, None).unwrap();
                self.tokens.push((token, true));
            }
            6 => {
                let live: Vec<_> = (0..self.tokens.len()).filter(|at| self.tokens[*at].1).collect();
                if live.is_empty() {
                    return false;
                }
                let (token, works) = &mut self.tokens[live[random.below(live.len())]];
                shop.store.revoke_credential(token).unwrap();
                *works = false;
                return true;
            }
            _ => {
                let at = random.below(ACTIONS.len());
                self.allowed[at] = !self.allowed[at];
                shop.put(ACTIONS[at], !self.allowed[at]);
                return !self.allowed[at];
            }
        }
        false
    }

    fn live(&self) -> Vec<usize> {
        (0..self.events.len()).filter(|at| !self.events[*at].erased).collect()
    }

    fn tell(&mut self, shop: &Shop, random: &mut Random) {
        let live = self.live();
        if live.is_empty() {
            return;
        }
        let source = live[random.below(live.len())];
        let mut fact: FactRequest = from(self.events[source].id, record(json!(source), ALWAYS));
        fact.claim.subject = subject(self.facts.len());
        shop.store.change_fact(&shop.caller, &fact, || NOW).unwrap();
        self.facts.push(Told { source });
    }

    fn erase(&mut self, shop: &Shop, random: &mut Random) -> bool {
        let live = self.live();
        if live.is_empty() {
            return false;
        }
        let at = live[random.below(live.len())];
        shop.erase(self.events[at].id);
        self.events[at].erased = true;
        if random.below(2) == 0 {
            purge(&shop.store);
        }
        true
    }

    /// Erases one more, so that each history has something to bring back.
    fn end(&mut self, shop: &Shop, random: &mut Random) {
        if !self.erase(shop, random) {
            let id = shop.capture("the last review");
            self.events.push(Captured { id, erased: false });
            self.erase(shop, random);
        }
    }

    const fn lengths(&self) -> Lengths {
        Lengths { events: self.events.len(), facts: self.facts.len() }
    }

    fn check(&self, shop: &Shop, kept: Lengths, wrong: &mut Wrong) {
        for (at, event) in self.events.iter().enumerate() {
            let found = shop.store.event(&shop.caller, event.id, || NOW).unwrap().is_some();
            wrong.erased += usize::from(found && event.erased);
            wrong.other += usize::from(!event.erased && found != (at < kept.events));
        }
        for (at, fact) in self.facts.iter().enumerate() {
            let found = is_told(&shop.store, shop, at);
            let erased = self.events[fact.source].erased;
            wrong.erased += usize::from(found && erased);
            wrong.other += usize::from(!erased && found != (at < kept.facts));
        }
        for (token, works) in &self.tokens {
            let works_there = shop.store.authenticate(token, NOW).is_ok();
            wrong.access += usize::from(works_there && !works);
            wrong.other += usize::from(!works_there && *works);
        }
        for (action, allowed) in ACTIONS.iter().zip(self.allowed) {
            let there = shop.store.check_access(&shop.caller, &scope(SCOPE), *action, || NOW);
            wrong.access += usize::from(there.is_ok() && !allowed);
            wrong.other += usize::from(there.is_err() && allowed);
        }
    }
}

fn is_told(store: &Store, shop: &Shop, fact: usize) -> bool {
    let question = Question {
        subject: subject(fact),
        predicate: None,
        qualifiers: [].into(),
        valid_at: Some(NOW),
        known_at: None,
        limit: 10,
    };
    let claims = store.ask(&shop.caller, &scope(SCOPE), &question, || NOW).unwrap().claims;
    claims.iter().any(|claim| !claim.versions.is_empty())
}

async fn history(seed: u64, wrong: &mut Wrong) {
    let (disks, mut random) = (Disks::new(), Random(seed));
    let mut shop = Shop::new(&disks.at("data"), disks.places());
    // Asserting is needed to tell facts, so it is only taken away at the end.
    let mut model = Model { allowed: [true, false, true], ..Model::default() };
    let (mut made, mut taken) = (Vec::new(), Vec::new());
    for at in 0..STEPS {
        if at == 5 || random.below(12) == 0 {
            made.push((shop.back_up(50).await.unwrap().id, model.lengths()));
            taken.push(0);
        }
        // The model tells facts only while that is allowed.
        if !model.allowed[2] {
            model.allowed[2] = true;
            shop.put(Action::Assert, false);
        }
        if model.step(&shop, &mut random) {
            for taken in &mut taken {
                *taken += 1;
            }
        }
        if random.below(3) == 0 {
            shop.publisher.publish().await.unwrap();
        }
    }
    model.end(&shop, &mut random);
    for taken in &mut taken {
        *taken += 1;
    }
    shop.publisher.publish().await.unwrap();
    drop(shop);
    let chosen = random.below(made.len());
    let (id, kept) = made[chosen];
    let wanted = Wanted { checkpoint: Some(id), ..Wanted::default() };
    let done = restore(&disks.places(), &disks.at("new"), wanted).await.unwrap();
    wrong.count(taken[chosen], done.changes);
    let restored = Shop::reopen(&disks.at("new"), disks.places());
    model.check(&restored, kept, wrong);
    purge(&restored.store);
    model.check(&restored, kept, wrong);
    move_on(&restored.store, &disks);
}

/// A restored store knows of erased events that it never had, and can move all the same.
fn move_on(store: &Store, disks: &Disks) {
    export(store, None, &disks.at("export"), NOW).unwrap();
    let wanted = anvay_export::Wanted::default();
    import(&disks.at("export"), &disks.at("moved"), wanted, NOW).unwrap();
}

fn share(share: usize) -> Wrong {
    let runtime =
        tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build();
    let mut wrong = Wrong::default();
    runtime.unwrap().block_on(async {
        for at in (share..HISTORIES).step_by(SHARES) {
            history(SEED + at as u64, &mut wrong).await;
        }
    });
    wrong
}

#[test]
fn v10b_00_restored_histories_match_a_model() {
    let shares: Vec<Wrong> = std::thread::scope(|threads| {
        // All must have started before the first is waited for.
        #[allow(clippy::needless_collect)]
        let runs: Vec<_> = (0..SHARES).map(|at| threads.spawn(move || share(at))).collect();
        runs.into_iter().map(|run| run.join().unwrap()).collect()
    });
    let sum = |of: fn(&Wrong) -> usize| shares.iter().map(of).sum::<usize>();
    let (other, erased) = (sum(|wrong| wrong.other), sum(|wrong| wrong.erased));
    let (access, after) = (sum(|wrong| wrong.access), sum(|wrong| wrong.after));
    let without = sum(|wrong| wrong.without);
    // Read by the merge gate as evidence.
    let report = json!({ "metrics": {
        "histories": HISTORIES,
        "restore_mismatches": other,
        "erased_returned": erased,
        "withdrawn_access_returned": access,
        "changes_after_checkpoints": after,
        "histories_without_changes": without,
    }});
    if !BUCKETS {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("v10b-metrics.json");
        std::fs::write(path, report.to_string()).unwrap();
    }
    assert_eq!((other, erased, access, without), (0, 0, 0, 0));
    assert!(after >= HISTORIES, "{after}");
}

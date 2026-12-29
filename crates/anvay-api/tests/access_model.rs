//! Compares managed access with an independent reference, and replaces tokens under load.
#![allow(clippy::too_many_lines)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod support;

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::Instant;

use anvay_api::{AccessCommand, run_access_command};
use anvay_core::{Action, Principal, ScopePath, Timestamp};
use anvay_storage::{Access, Options, Store};
use reqwest::Client;
use serde_json::{Value, json};
use support::{ACTOR, SCOPE, Server, body, capture, command, event_id};
use uuid::Uuid;

// These match verification/V02c/workload.toml.
const SEED: u64 = 20_261_229;
const STEPS: usize = 10_000;
const ROTATIONS: usize = 200;

const TENANTS: usize = 3;
const ACTORS: usize = 6;
const SCOPES: usize = 5;
const CLIENTS: usize = 4;
const ACTIONS: [Action; 8] = [
    Action::Capture,
    Action::Lookup,
    Action::Recall,
    Action::Operate,
    Action::Assert,
    Action::Decide,
    Action::Erase,
    Action::Promote,
];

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

    fn some(&mut self, limit: usize) -> Vec<usize> {
        (0..=self.below(2)).map(|_| self.below(limit)).collect()
    }
}

/// The moment from which it does not work any more. Withdrawn is 0.
type End = i64;

struct Token {
    tenant: usize,
    actor: usize,
    text: String,
    id: String,
    end: End,
}

/// The reference, on plain numbers. It uses no product code.
#[derive(Default)]
struct Reference {
    grants: HashMap<(usize, usize, usize, usize), End>,
    tokens: Vec<Token>,
}

impl Reference {
    fn allows(&self, token: &Token, place: (usize, usize), now: i64) -> bool {
        let grant = self.grants.get(&(token.tenant, token.actor, place.0, place.1));
        now < token.end && grant.is_some_and(|end| now < *end)
    }
}

/// Names of which some are the start of others.
fn scope(index: usize) -> ScopePath {
    ScopePath::parse(&format!("org:o/ws:{}", "a".repeat(index + 1))).unwrap()
}

fn actor(index: usize) -> Principal {
    Principal::parse(&format!("agent:{}", "b".repeat(index + 1))).unwrap()
}

struct Model {
    store: Store,
    tenants: Vec<Uuid>,
    reference: Reference,
    random: Random,
    now: i64,
}

impl Model {
    fn run(&self, command: AccessCommand) -> Result<Value, String> {
        run_access_command(&self.store, command, Timestamp::from_micros(self.now))
    }

    fn end(&mut self) -> Option<i64> {
        // Some have passed already.
        let after = i64::try_from(self.random.below(400)).unwrap() - 20;
        (self.random.below(2) == 0).then_some(self.now + after)
    }

    /// Runs a random command. Returns whether it should have worked, and whether it has.
    fn change(&mut self) -> (bool, bool) {
        let (tenant, who) = (self.random.below(TENANTS), self.random.below(ACTORS));
        let (places, kinds) = (self.random.some(SCOPES), self.random.some(ACTIONS.len()));
        let (id, named) = (Some(self.tenants[tenant]), actor(who));
        let scopes = places.iter().map(|place| scope(*place)).collect();
        let actions = kinds.iter().map(|kind| ACTIONS[*kind]).collect();
        let keys: Vec<_> = places
            .iter()
            .flat_map(|place| kinds.iter().map(move |kind| (tenant, who, *place, *kind)))
            .collect();
        let grants = &self.reference.grants;
        let mut has = grants.iter().filter(|(key, _)| (key.0, key.1) == (tenant, who));
        match self.random.below(20) {
            0..8 => {
                let until = self.end();
                let should = until.is_none_or(|end| end > self.now);
                if should {
                    let ends = keys.into_iter().map(|key| (key, until.unwrap_or(i64::MAX)));
                    self.reference.grants.extend(ends);
                }
                let until = until.map(Timestamp::from_micros);
                let command =
                    AccessCommand::Grant { tenant: id, actor: named, scopes, actions, until };
                (should, self.run(command).is_ok())
            }
            8..11 => {
                let should = keys.iter().all(|key| grants.contains_key(key));
                if should {
                    self.reference.grants.extend(keys.into_iter().map(|key| (key, 0)));
                }
                let command = AccessCommand::Withdraw { tenant: id, actor: named, scopes, actions };
                (should, self.run(command).is_ok())
            }
            11..17 => {
                let can = has.any(|(_, end)| self.now < *end);
                let until = self.end();
                let should = can && until.is_none_or(|end| end > self.now);
                let command = AccessCommand::Issue {
                    tenant: id,
                    actor: named,
                    until: until.map(Timestamp::from_micros),
                };
                let done = self.run(command);
                if let Ok(made) = &done {
                    let text = |name: &str| made[name].as_str().unwrap().to_owned();
                    let end = until.unwrap_or(i64::MAX);
                    let (text, id) = (text("token"), text("credential"));
                    self.reference.tokens.push(Token { tenant, actor: who, text, id, end });
                }
                (should, done.is_ok())
            }
            17..19 if !self.reference.tokens.is_empty() => {
                let chosen = self.random.below(self.reference.tokens.len());
                let token = &mut self.reference.tokens[chosen];
                let (credential, should) = (token.id.clone(), token.tenant == tenant);
                if should {
                    token.end = 0;
                }
                let command = AccessCommand::Revoke { tenant: id, credential };
                (should, self.run(command).is_ok())
            }
            _ => {
                let mut should = has.next().is_some();
                let ends = self.reference.grants.iter_mut();
                ends.filter(|(key, _)| (key.0, key.1) == (tenant, who))
                    .for_each(|(_, end)| *end = 0);
                for token in &mut self.reference.tokens {
                    if (token.tenant, token.actor) == (tenant, who) {
                        (token.end, should) = (0, true);
                    }
                }
                let command = AccessCommand::Remove { tenant: id, actor: named };
                (should, self.run(command).is_ok())
            }
        }
    }

    /// Uses one of the newest tokens. The others would mostly be withdrawn.
    fn check(&mut self) -> Option<(bool, bool)> {
        let tokens = &self.reference.tokens;
        let back = self.random.below(12);
        let token = tokens.len().checked_sub(back + 1).map(|chosen| &tokens[chosen])?;
        let whose = (token.tenant, token.actor);
        let granted = self.reference.grants.keys().filter(|key| (key.0, key.1) == whose);
        let mut granted: Vec<_> = granted.collect();
        granted.sort_unstable();
        // Half of them where there is a grant, or was one.
        let place = if self.random.below(2) == 0 && !granted.is_empty() {
            let key = granted[self.random.below(granted.len())];
            (key.2, key.3)
        } else {
            (self.random.below(SCOPES), self.random.below(ACTIONS.len()))
        };
        let now = Timestamp::from_micros(self.now);
        let may = self.store.authenticate(&token.text, now).and_then(|caller| {
            self.store.check_access(&caller, &scope(place.0), ACTIONS[place.1], || now)
        });
        Some((self.reference.allows(token, place, self.now), may.is_ok()))
    }
}

/// Nothing is written for a store in memory, as in the other policy tests.
fn write_metrics(dir: &Path, name: &str, report: &Value) {
    let kind = Command::new("stat").args(["-f", "-c", "%T"]).arg(dir).output().unwrap();
    if kind.status.success() && ![&b"tmpfs"[..], b"ramfs"].contains(&kind.stdout.trim_ascii()) {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        std::fs::write(path, report.to_string()).unwrap();
    }
}

#[test]
fn v02c_14_ten_thousand_steps_match_the_reference() {
    // Beside the build, since the system folder for temporary files may be in memory.
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let store = Store::open(dir.path(), Options::default()).unwrap();
    let tenants = (0..TENANTS).map(|_| store.create_tenant().unwrap()).collect();
    let (reference, random) = (Reference::default(), Random(SEED));
    let mut model = Model { store, tenants, reference, random, now: 1_000 };
    let mut steps = Vec::new();
    while steps.len() < STEPS {
        model.now += 1;
        let step = if model.random.below(3) == 0 { Some(model.change()) } else { model.check() };
        steps.extend(step);
    }
    let wrong = steps.iter().filter(|(want, got)| want != got).count();
    let report = json!({
        "metrics": { "access_steps": steps.len(), "access_mismatches": wrong },
        "access_steps": steps,
    });
    write_metrics(dir.path(), "v02c-metrics.json", &report);
    assert_eq!(wrong, 0);
}

#[test]
fn no_token_survives_the_removal_of_its_actor() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), Options::default()).unwrap();
    let tenant = Some(store.create_tenant().unwrap());
    let now = Timestamp::from_micros(1_000);
    let run = |command| run_access_command(&store, command, now);
    let grant = || AccessCommand::Grant {
        tenant,
        actor: actor(0),
        scopes: vec![scope(0)],
        actions: vec![Action::Capture],
        until: None,
    };
    for _ in 0..200 {
        run(grant()).unwrap();
        let both = Barrier::new(2);
        let issued = std::thread::scope(|threads| {
            let issue = threads.spawn(|| {
                both.wait();
                run(AccessCommand::Issue { tenant, actor: actor(0), until: None })
            });
            both.wait();
            run(AccessCommand::Remove { tenant, actor: actor(0) }).unwrap();
            issue.join().unwrap()
        });
        // Whichever was first, the token does not work.
        if let Ok(issued) = issued {
            assert!(store.authenticate(issued["token"].as_str().unwrap(), now).is_err());
        }
    }
}

#[test]
fn a_command_with_many_repetitions_or_grants_is_no_burden() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), Options::default()).unwrap();
    let tenant = Some(store.create_tenant().unwrap());
    let run = |scopes: Vec<ScopePath>, actions: &[Action]| {
        let (actor, actions) = (actor(0), actions.to_vec());
        let command = AccessCommand::Grant { tenant, actor, scopes, actions, until: None };
        run_access_command(&store, command, Timestamp::from_micros(1))
    };
    // All pairs of these would be 1.6 billion.
    let done = run(vec![scope(0); 20_000], &ACTIONS.repeat(10_000)).unwrap();
    assert_eq!(done["granted"], 8);
    for (scopes, actions) in [(vec![], &ACTIONS[..]), (vec![scope(0)], &[])] {
        assert!(run(scopes.clone(), actions).unwrap_err().contains("at least one"));
        let actions = actions.to_vec();
        let nothing = AccessCommand::Withdraw { tenant, actor: actor(7), scopes, actions };
        assert!(run_access_command(&store, nothing, Timestamp::from_micros(1)).is_err());
    }
    let many =
        |count| (0..count).map(|n| ScopePath::parse(&format!("org:o/ws:{n}")).unwrap()).collect();
    assert!(run(many(1_251), &ACTIONS).unwrap_err().contains("at most 10000"));
    assert_eq!(run(many(1_250), &ACTIONS).unwrap()["granted"], 10_000);
}

#[test]
fn a_list_shows_one_moment() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), Options::default()).unwrap();
    let tenant = store.create_tenant().unwrap();
    let run = |command| run_access_command(&store, command, Timestamp::from_micros(1)).unwrap();
    let ended = AtomicBool::new(false);
    std::thread::scope(|threads| {
        threads.spawn(|| {
            for _ in 0..200 {
                let (scopes, actions) = (vec![scope(0)], vec![Action::Capture]);
                let (tenant, actor) = (Some(tenant), actor(0));
                let named = actor.clone();
                run(AccessCommand::Grant { tenant, actor: named, scopes, actions, until: None });
                run(AccessCommand::Issue { tenant, actor: actor.clone(), until: None });
                run(AccessCommand::Remove { tenant, actor });
            }
            ended.store(true, Ordering::Relaxed);
        });
        while !ended.load(Ordering::Relaxed) {
            let [Access { credentials, grants, .. }] = &store.access(Some(tenant)).unwrap()[..]
            else {
                panic!()
            };
            // The grant is made before each token and withdrawn with it.
            let is_live = credentials.iter().any(|each| !each.revoked);
            assert!(!is_live || grants.iter().any(|grant| !grant.revoked));
        }
    });
}

#[test]
fn an_end_that_cannot_be_shown_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), Options::default()).unwrap();
    let tenant = Some(store.create_tenant().unwrap());
    let run = |command| run_access_command(&store, command, Timestamp::from_micros(1));
    let grant = |until| {
        let (scopes, actions) = (vec![scope(0)], vec![Action::Capture]);
        run(AccessCommand::Grant { tenant, actor: actor(0), scopes, actions, until })
    };
    let until = Some(Timestamp::from_micros(i64::MAX));
    assert!(grant(until).unwrap_err().contains("too late"));
    grant(None).unwrap();
    assert!(run(AccessCommand::Issue { tenant, actor: actor(0), until }).is_err());
}

#[test]
fn only_what_still_worked_is_counted_as_removed() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), Options::default()).unwrap();
    let tenant = Some(store.create_tenant().unwrap());
    let run = |now, command| run_access_command(&store, command, Timestamp::from_micros(now));
    for (place, until) in [(0, None), (1, Some(Timestamp::from_micros(50)))] {
        let (scopes, actions) = (vec![scope(place)], vec![Action::Capture]);
        run(10, AccessCommand::Grant { tenant, actor: actor(0), scopes, actions, until }).unwrap();
        run(10, AccessCommand::Issue { tenant, actor: actor(0), until }).unwrap();
    }
    let removed = run(60, AccessCommand::Remove { tenant, actor: actor(0) }).unwrap();
    let counted = [&removed["credentials_withdrawn"], &removed["grants_withdrawn"]];
    assert_eq!(counted, [&json!(1), &json!(1)]);
    let shown = run(60, AccessCommand::List { tenant }).unwrap();
    let all = shown["tenants"][0]["credentials"].as_array().unwrap();
    assert!(all.iter().all(|each| each["withdrawn"] == true));
}

fn access(dir: &Path, args: &[&str]) -> Value {
    let mut command = Command::new(env!("CARGO_BIN_EXE_anvaydb"));
    let output = command.args(["access", "--data-dir"]).arg(dir).args(args).output().unwrap();
    assert!(output.status.success());
    serde_json::from_slice(&output.stdout).unwrap()
}

/// A token of this test, and when it was withdrawn.
struct Issued {
    token: String,
    id: String,
    asked: Option<Instant>,
    done: Option<Instant>,
}

/// One request: which token it had, when it began and ended, and whether it was answered.
type Sent = (usize, Instant, Instant, bool);

struct Load {
    client: Client,
    url: String,
    tokens: Mutex<Vec<Issued>>,
    sent: Mutex<Vec<Sent>>,
    ended: AtomicBool,
}

impl Load {
    async fn send(&self, which: usize) {
        let token = self.tokens.lock().unwrap()[which].token.clone();
        let began = Instant::now();
        let reply = self.client.get(&self.url).bearer_auth(token).send().await.unwrap();
        let answered = match reply.status().as_u16() {
            200 => true,
            // The second if it was withdrawn after the sign-in: the event is hidden then.
            401 | 404 => false,
            other => unreachable!("status {other}"),
        };
        self.sent.lock().unwrap().push((which, began, Instant::now(), answered));
    }

    /// In turn with the newest token and the one before.
    async fn run(self: Arc<Self>, client: usize) {
        for turn in client.. {
            if self.ended.load(Ordering::Relaxed) {
                return;
            }
            let newest = self.tokens.lock().unwrap().len() - 1;
            self.send(newest.saturating_sub(turn % 2)).await;
        }
    }

    fn issue(&self, dir: &Path) {
        let made = access(dir, &["issue", "--actor", ACTOR]);
        let text = |name: &str| made[name].as_str().unwrap().to_owned();
        let (token, id) = (text("token"), text("credential"));
        self.tokens.lock().unwrap().push(Issued { token, id, asked: None, done: None });
    }

    /// Replaces the newest token. Returns how long the two commands took.
    async fn rotate(self: &Arc<Self>, dir: &Path, old: usize) -> f64 {
        let (load, folder, began) = (Arc::clone(self), dir.to_owned(), Instant::now());
        tokio::task::spawn_blocking(move || load.issue(&folder)).await.unwrap();
        let mut took = began.elapsed();
        self.send(old + 1).await;
        let id = self.tokens.lock().unwrap()[old].id.clone();
        let (folder, began) = (dir.to_owned(), Instant::now());
        self.tokens.lock().unwrap()[old].asked = Some(began);
        let withdraw = move || access(&folder, &["revoke", "--credential", &id]);
        tokio::task::spawn_blocking(withdraw).await.unwrap();
        let done = Instant::now();
        took += done - began;
        self.tokens.lock().unwrap()[old].done = Some(done);
        self.send(old).await;
        took.as_secs_f64() * 1_000.0
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v02c_03_tokens_are_replaced_under_load() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let server = Server::spawn(command(dir.path()));
    access(dir.path(), &["new-tenant"]);
    let grant = ["grant", "--actor", ACTOR, "--scope", SCOPE, "--action", "capture,lookup"];
    access(dir.path(), &grant);
    let load = Arc::new(Load {
        client: Client::new(),
        url: String::new(),
        tokens: Mutex::default(),
        sent: Mutex::default(),
        ended: AtomicBool::new(false),
    });
    load.issue(dir.path());
    let first = load.tokens.lock().unwrap()[0].token.clone();
    let id = event_id(capture(&server.base, &first, &body("k", "a")).await).await;
    let mut load = Arc::into_inner(load).unwrap();
    load.url = format!("{}/v1/events/{id}", server.base);
    let load = Arc::new(load);
    let clients: Vec<_> =
        (0..CLIENTS).map(|client| tokio::spawn(Arc::clone(&load).run(client))).collect();
    let mut times = Vec::new();
    for old in 0..ROTATIONS {
        times.push(load.rotate(dir.path(), old).await);
    }
    load.ended.store(true, Ordering::Relaxed);
    for client in clients {
        client.await.unwrap();
    }

    let (tokens, sent) = (load.tokens.lock().unwrap(), load.sent.lock().unwrap());
    // For each token that was replaced: the time, then how many requests had it while it was valid,
    // how many of those were refused, how many began after it was withdrawn, and how many of
    // those were answered. The last token is never replaced, so it counts with the one before.
    let rows: Vec<_> = tokens
        .iter()
        .zip(&times)
        .enumerate()
        .map(|(which, (token, took))| {
            let (asked, done) = (token.asked.unwrap(), token.done.unwrap());
            let of = |late: bool, answered: Option<bool>| {
                let is_meant = |(token, began, ended, got): &&Sent| {
                    let in_time = if late { *began > done } else { *ended < asked };
                    // Whenever it was sent, since that token stays valid.
                    let is_left = *token == ROTATIONS && which + 1 == ROTATIONS && !late;
                    (is_left || *token == which && in_time)
                        && answered.is_none_or(|wanted| wanted == *got)
                };
                sent.iter().filter(is_meant).count()
            };
            json!([
                took,
                of(false, None),
                of(false, Some(false)),
                of(true, None),
                of(true, Some(true))
            ])
        })
        .collect();
    let sum = |column: usize| rows.iter().map(|row| row[column].as_u64().unwrap()).sum::<u64>();
    let report = json!({
        "metrics": {
            "rotations": rows.len(),
            "refused_while_valid": sum(2),
            "accepted_after_withdrawal": sum(4),
            "rotation_max_ms": times.iter().copied().fold(0.0, f64::max),
        },
        "rotations": rows,
    });
    write_metrics(dir.path(), "v02c-rotation-metrics.json", &report);
    assert!(sent.iter().any(|(token, ..)| *token == ROTATIONS));
    assert_eq!((sum(2), sum(4)), (0, 0));
    assert!(rows.iter().all(|row| row[1].as_u64() > Some(0) && row[3].as_u64() > Some(0)));
}

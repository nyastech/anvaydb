//! Replaces tokens while others send requests.
#![allow(clippy::too_many_lines)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod support;

use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use reqwest::Client;
use serde_json::{Value, json};
use support::{ACTOR, SCOPE, Server, body, capture, command, event_id, write_metrics};

// This matches verification/V02c/workload.toml.
const ROTATIONS: usize = 200;
const CLIENTS: usize = 4;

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

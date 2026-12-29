//! Backing up and restoring with the real executable. See `verification/V10b/cases.md`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
// Each test tells one story from start to end.
#![allow(clippy::too_many_lines)]

mod support;

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use anvay_storage::{Options, Store, StoreError};
use reqwest::{Client, Response};
use serde_json::{Value, json};
use support::{SCOPE, Server, TOKEN, assert_error, body, capture, command, event_id, lookup};
use tempfile::TempDir;
use tokio::time::{Instant, sleep};

const NEXT_TOKEN: &str = "11112222333344445555666677778888";
const PRIVATE: &str = "q8Zr2Hf4";
const SOON: Duration = Duration::from_secs(60);

/// The folders of one test, as if on several machines.
struct Disks(TempDir);

impl Disks {
    fn new() -> Self {
        let disks = Self(tempfile::tempdir().unwrap());
        for name in ["checkpoints", "ledger", "mark"] {
            fs::create_dir(disks.at(name)).unwrap();
        }
        disks
    }

    fn at(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn set_places<'a>(&self, command: &'a mut Command) -> &'a mut Command {
        let url = |name| format!("file://{}", self.at(name).display());
        command
            .env("ANVAY_BACKUP_URL", url("checkpoints"))
            .env("ANVAY_LEDGER_URL", url("ledger"))
            .env("ANVAY_MARK_URL", url("mark"))
    }

    fn server(&self, data: &str, token: &str) -> Command {
        let mut command = command(&self.at(data));
        command.args(["--profile", "demo"]).env("ANVAY_DEMO_TOKEN", token);
        self.set_places(&mut command);
        command
    }

    fn start(&self, data: &str, token: &str) -> Server {
        Server::spawn(self.server(data, token))
    }

    /// `anvaydb backup` or `restore`.
    fn tool(&self, name: &str, data: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_anvaydb"));
        command.arg(name).arg("--data-dir").arg(self.at(data));
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        self.set_places(&mut command);
        command
    }

    fn run(&self, name: &str, data: &str) -> Output {
        self.tool(name, data).output().unwrap()
    }

    fn manifests(&self) -> usize {
        let mut found = files(&self.at("checkpoints"));
        found.retain(|file| file.ends_with("manifest.json"));
        found.len()
    }
}

fn files(folder: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        // A server that was killed also leaves its socket, which cannot be read.
        if path.is_dir() {
            found.extend(files(&path));
        } else if path.is_file() {
            found.push(path);
        }
    }
    found
}

fn succeeded(output: &Output) -> String {
    let said = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(output.status.success(), "{said}{}", String::from_utf8_lossy(&output.stderr));
    said
}

/// Waits until this many checkpoints are complete.
async fn until_backed_up(disks: &Disks, count: usize) {
    let end = Instant::now() + SOON;
    while disks.manifests() < count {
        assert!(Instant::now() < end);
        sleep(Duration::from_millis(50)).await;
    }
}

async fn post(base: &str, token: &str, path: &str, body: &Value) -> Response {
    let request = Client::new().post(format!("{base}/v1/{path}")).bearer_auth(token);
    request.json(body).send().await.unwrap()
}

async fn erase(base: &str, token: &str, event: &str) -> String {
    let body = json!({ "scope": SCOPE, "event_ids": [event] });
    let erased: Value = post(base, token, "events/erase", &body).await.json().await.unwrap();
    erased["erasures"][0].as_str().unwrap().to_owned()
}

/// Waits until the erasure is in one of these states.
async fn until(base: &str, token: &str, id: &str, status: &str) -> Value {
    let end = Instant::now() + SOON;
    loop {
        let request = Client::new().get(format!("{base}/v1/erasures/{id}")).bearer_auth(token);
        let state: Value = request.send().await.unwrap().json().await.unwrap();
        if state["status"] == status {
            return state;
        }
        assert_ne!(state["status"], "complete");
        assert!(Instant::now() < end, "{state}");
        sleep(Duration::from_millis(20)).await;
    }
}

fn review(reviewer: &str, reason: &str) -> Value {
    let mut sent = body(reviewer, "");
    sent["content"] = json!({ "kind": "json", "data": { "review": {
        "subject": "company directories", "decision": "reject", "reviewer": reviewer,
        "campaign": { "country": "us" }, "reason": reason,
    } } });
    sent["context"]["labels"] = json!(["run:7"]);
    sent
}

/// All that a recall, the belief and a fact tell, once the index has caught up.
async fn told(base: &str, token: &str) -> String {
    let recall = json!({
        "scope": SCOPE, "query": format!("directories resell {PRIVATE}"),
        "campaign": { "country": "us" },
    });
    let end = Instant::now() + SOON;
    let recalled = loop {
        let answer: Value = post(base, token, "recall", &recall).await.json().await.unwrap();
        if answer["index"]["up_to_date"] == true {
            break answer["layers"].clone();
        }
        assert!(Instant::now() < end, "{answer}");
        sleep(Duration::from_millis(20)).await;
    };
    let question = json!({ "scope": SCOPE, "subject": "atlas" });
    let fact: Value = post(base, token, "facts/ask", &question).await.json().await.unwrap();
    format!("{recalled}{fact}")
}

#[tokio::test]
async fn v10b_01_02_a_restored_server_tells_nothing_that_was_erased() {
    let disks = Disks::new();
    let server = disks.start("data", TOKEN);
    let base = &server.base;
    let kept = event_id(capture(base, TOKEN, &review("user:asha", "They resell.")).await).await;
    let private = review("user:lena", &format!("They resell {PRIVATE}."));
    let gone = event_id(capture(base, TOKEN, &private).await).await;
    let fact = json!({
        "scope": SCOPE, "subject": "atlas", "predicate": "note", "value": PRIVATE,
        "verified": true, "valid": { "from": "2026-01-01T00:00:00Z" }, "sources": [gone],
    });
    assert_eq!(post(base, TOKEN, "facts", &fact).await.status(), 201);
    assert!(told(base, TOKEN).await.contains(PRIVATE));
    drop(server);
    let said = succeeded(&disks.run("backup", "data"));
    assert!(said.starts_with("made checkpoint "), "{said}");
    // The new token takes the place of the old one.
    let server = disks.start("data", NEXT_TOKEN);
    let id = erase(&server.base, NEXT_TOKEN, &gone).await;
    until(&server.base, NEXT_TOKEN, &id, "complete").await;
    drop(server);
    fs::remove_dir_all(disks.at("data")).unwrap();

    let said = succeeded(&disks.run("restore", "new"));
    assert!(said.contains("with 3 changes") && said.contains("pending"), "{said}");
    // Before a server starts, since the demo would withdraw the old token by itself.
    let store = Store::open(&disks.at("new"), Options::default()).unwrap();
    let now = anvay_worker::now();
    assert!(matches!(store.authenticate(TOKEN, now), Err(StoreError::Denied)));
    store.authenticate(NEXT_TOKEN, now).unwrap();
    drop(store);
    let server = disks.start("new", NEXT_TOKEN);
    let base = &server.base;
    assert_error(lookup(base, TOKEN, &kept).await, 401, "UNAUTHENTICATED").await;
    for purged in [false, true] {
        if purged {
            until(base, NEXT_TOKEN, &id, "complete").await;
        }
        assert_eq!(lookup(base, NEXT_TOKEN, &kept).await.status(), 200);
        assert_error(lookup(base, NEXT_TOKEN, &gone).await, 404, "NOT_FOUND").await;
        let told = told(base, NEXT_TOKEN).await;
        assert!(told.contains("0 for and 1 against"), "{told}");
        for private in [PRIVATE, gone.as_str(), "user:lena"] {
            assert!(!told.contains(private), "{told}");
        }
    }
    drop(server);
    let has = |file: &PathBuf| {
        fs::read(file).unwrap().windows(PRIVATE.len()).any(|part| part == PRIVATE.as_bytes())
    };
    assert_eq!(files(&disks.at("new")).iter().filter(|file| has(file)).count(), 0);
}

#[tokio::test]
async fn v10b_09_an_erasure_completes_only_once_it_is_stored_outside() {
    let disks = Disks::new();
    let free = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap()
    };
    let mut command = disks.server("data", TOKEN);
    command.args(["--metrics-listen", &free.to_string()]);
    let server = Server::spawn(command);
    let base = &server.base;
    let event = event_id(capture(base, TOKEN, &body("1", PRIVATE)).await).await;
    until_backed_up(&disks, 1).await;
    fs::rename(disks.at("ledger"), disks.at("away")).unwrap();
    let id = erase(base, TOKEN, &event).await;
    assert_error(lookup(base, TOKEN, &event).await, 404, "NOT_FOUND").await;
    let state = until(base, TOKEN, &id, "recording").await;
    assert_eq!(state["completed_at"], Value::Null);
    let metrics = async || reqwest::get(format!("http://{free}/metrics")).await.unwrap().text();
    let text = metrics().await.await.unwrap();
    assert!(text.contains("\nanvay_ledger_pending_changes 1\n"), "{text}");
    assert!(!text.contains("\nanvay_ledger_oldest_pending_age_seconds 0.000000\n"), "{text}");
    assert!(text.contains("\nanvay_checkpoint_age_seconds "), "{text}");
    fs::rename(disks.at("away"), disks.at("ledger")).unwrap();
    let state = until(base, TOKEN, &id, "complete").await;
    assert!(state["completed_at"].is_string());
    let text = metrics().await.await.unwrap();
    assert!(text.contains("\nanvay_ledger_pending_changes 0\n"), "{text}");
}

#[tokio::test]
async fn v10b_09_without_the_settings_an_erasure_waits_until_the_backups_are_given_up() {
    let disks = Disks::new();
    let server = disks.start("data", TOKEN);
    let event = event_id(capture(&server.base, TOKEN, &body("1", PRIVATE)).await).await;
    until_backed_up(&disks, 1).await;
    drop(server);
    let without = |forget: bool| {
        let mut command = command(&disks.at("data"));
        command.args(["--profile", "demo"]).env("ANVAY_DEMO_TOKEN", TOKEN);
        if forget {
            command.arg("--forget-backups");
        }
        command
    };
    // The checkpoint still has it, and no ledger would tell a restore.
    let server = Server::spawn(without(false));
    let id = erase(&server.base, TOKEN, &event).await;
    until(&server.base, TOKEN, &id, "recording").await;
    drop(server);
    let refused = disks.server("data", TOKEN).arg("--forget-backups").output().unwrap();
    assert!(!refused.status.success());
    let server = Server::spawn(without(true));
    until(&server.base, TOKEN, &id, "complete").await;
    drop(server);
    // With them again, all of it is stored.
    let server = disks.start("data", TOKEN);
    until(&server.base, TOKEN, &id, "complete").await;
    drop(server);
    succeeded(&disks.run("restore", "new"));
    let server = disks.start("new", TOKEN);
    assert_error(lookup(&server.base, TOKEN, &event).await, 404, "NOT_FOUND").await;
}

#[tokio::test]
async fn v10b_11_the_old_server_stops_and_does_not_start_again() {
    let disks = Disks::new();
    let old = disks.start("data", TOKEN);
    let event = event_id(capture(&old.base, TOKEN, &body("1", "a review")).await).await;
    until_backed_up(&disks, 1).await;
    succeeded(&disks.run("restore", "new"));
    // It looks now and then, also while it has a change that it cannot store in the ledger.
    fs::rename(disks.at("ledger"), disks.at("ledger-away")).unwrap();
    erase(&old.base, TOKEN, &event).await;
    let end = Instant::now() + SOON;
    while Client::new().get(&old.base).send().await.is_ok() {
        assert!(Instant::now() < end);
        sleep(Duration::from_millis(100)).await;
    }
    drop(old);
    fs::rename(disks.at("ledger-away"), disks.at("ledger")).unwrap();
    let again = disks.server("data", TOKEN).stderr(Stdio::piped()).output().unwrap();
    assert!(!again.status.success());
    assert!(String::from_utf8_lossy(&again.stderr).contains("another copy of this store"));
    // The new one starts, also while the place of the mark is gone.
    fs::rename(disks.at("mark"), disks.at("away")).unwrap();
    let server = disks.start("new", TOKEN);
    assert_eq!(capture(&server.base, TOKEN, &body("2", "a review")).await.status(), 202);
}

/// Runs it again and again, killing it a little later each time, until it ends by itself.
/// Returns how often it was killed. `is_done` looks after each kill whether it had done its work.
fn kill_until_done(run: impl Fn() -> Command, is_done: impl Fn() -> bool) -> usize {
    let mut kills = 0;
    loop {
        let mut child = run().spawn().unwrap();
        let end = std::time::Instant::now() + Duration::from_millis(2 * kills as u64);
        let ended = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if std::time::Instant::now() > end {
                break None;
            }
            std::thread::sleep(Duration::from_micros(200));
        };
        if let Some(status) = ended {
            let mut said = String::new();
            child.stderr.take().unwrap().read_to_string(&mut said).unwrap();
            assert!(status.success(), "after {kills} kills: {said}");
            return kills;
        }
        child.kill().unwrap();
        child.wait().unwrap();
        kills += 1;
        if is_done() {
            return kills;
        }
    }
}

#[tokio::test]
async fn v10b_13_15_a_backup_and_a_restore_can_be_killed_at_any_moment() {
    let disks = Disks::new();
    let server = disks.start("data", TOKEN);
    let kept = event_id(capture(&server.base, TOKEN, &body("1", "a review")).await).await;
    let gone = event_id(capture(&server.base, TOKEN, &body("2", PRIVATE)).await).await;
    drop(server);
    let before = disks.manifests();
    let kills = kill_until_done(|| disks.tool("backup", "data"), || false);
    assert!(kills > 5, "{kills}");
    // One that was killed after its manifest is complete, too.
    let made = disks.manifests();
    assert!(made > before);
    // The last one has cleared what the others left.
    let store = fs::read_dir(disks.at("checkpoints")).unwrap().next().unwrap().unwrap();
    assert_eq!(fs::read_dir(store.path()).unwrap().count(), made);
    let server = disks.start("data", TOKEN);
    let id = erase(&server.base, TOKEN, &gone).await;
    until(&server.base, TOKEN, &id, "complete").await;
    drop(server);

    // Either no server opens it, or it is complete. The rest of this test then tells whether
    // it is right.
    let is_open = || {
        if disks.at("new/ISOLATED").exists() {
            let started = disks.server("new", TOKEN).output().unwrap();
            assert!(!started.status.success());
            return false;
        }
        disks.at("new/FORMAT").exists()
    };
    let kills = kill_until_done(|| disks.tool("restore", "new"), is_open);
    assert!(kills > 5, "{kills}");
    let server = disks.start("new", TOKEN);
    assert_eq!(lookup(&server.base, TOKEN, &kept).await.status(), 200);
    assert_error(lookup(&server.base, TOKEN, &gone).await, 404, "NOT_FOUND").await;
}

#[test]
fn v10b_17_wrong_settings_change_nothing() {
    let disks = Disks::new();
    let without_ledger = |command: &mut Command| {
        command.env_remove("ANVAY_LEDGER_URL").stderr(Stdio::piped()).output().unwrap()
    };
    let refused = [
        without_ledger(&mut disks.server("data", TOKEN)),
        without_ledger(&mut disks.tool("restore", "data")),
        disks.run("backup", "data"),
        disks.server("data", TOKEN).env("ANVAY_MARK_URL", "s3://mark").output().unwrap(),
        disks.run("restore", "data"),
    ];
    for output in refused {
        assert!(!output.status.success());
    }
    assert!(!disks.at("data").exists());
    let help = disks.tool("restore", "data").arg("--help").output().unwrap();
    assert!(help.status.success());
}

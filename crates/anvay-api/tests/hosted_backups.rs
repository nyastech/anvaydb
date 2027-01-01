//! Backups of a server that a service runs for others, with the real executable. See
//! `verification/V12d/cases.md`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
// Each test tells one story from start to end.
#![allow(clippy::too_many_lines)]

#[path = "support/disks.rs"]
mod disks;
mod support;

// The same stand-in for S3 as for the tests of the places.
#[allow(dead_code)]
#[path = "../../anvay-backup/tests/support/bucket.rs"]
mod bucket;

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anvay_api::{BackupCommand, ask_server};
use bucket::{Bucket, Running};
use disks::*;
use serde_json::{Value, json};
use support::{SCOPE, Server, TOKEN, body, capture, lookup, write_metrics};
use tokio::time::sleep;

/// This matches verification/V12d/workload.toml.
const KEY_CHANGES: usize = 100;
/// The keys of the three places in a file each, which the service of the stand-in alone takes.
struct Role<'a> {
    disks: &'a Disks,
    bucket: Bucket,
    running: Running,
}

impl<'a> Role<'a> {
    fn new(disks: &'a Disks) -> Self {
        let bucket = Bucket::new(&disks.at("s3"));
        let running = bucket.start();
        Self { disks, bucket, running }
    }

    fn file(&self, place: &str) -> PathBuf {
        self.disks.at(&format!("{place}-keys.json"))
    }

    /// Writes new keys as a program should that replaces them: at once, and not in pieces.
    fn write(&self, place: &str, number: usize) {
        let keys = json!({
            "Version": 1, "AccessKeyId": format!("{place}-id-{number}"),
            "SecretAccessKey": format!("{place}-secret-{number}"),
            "SessionToken": format!("{place}-session-{number}"),
            "Expiration": "2027-01-01T01:00:00Z",
        });
        let new = self.file(place).with_extension("new");
        fs::write(&new, keys.to_string()).unwrap();
        fs::rename(new, self.file(place)).unwrap();
    }

    /// New keys are valid before anybody has them, and only the last ones still are too.
    fn renew(&self, place: &str, number: usize) {
        let last = number.saturating_sub(1);
        self.bucket.take_only(place, &[of(place, last), of(place, number)]);
        self.write(place, number);
    }

    /// The old keys end at once.
    fn change(&self, place: &str, number: usize) {
        self.renew(place, number);
        self.bucket.take_only(place, &[of(place, number)]);
    }

    fn change_all(&self, number: usize) {
        for (_, place) in PLACES {
            self.change(place, number);
        }
    }

    fn server(&self, data: &str) -> Command {
        let mut command = self.disks.server(data);
        self.set(&mut command);
        command
    }

    fn set(&self, command: &mut Command) {
        for (name, place) in PLACES {
            command
                .env(format!("ANVAY_{name}_URL"), format!("s3://{place}/shop"))
                .env(format!("ANVAY_{name}_S3_KEYS_FILE"), self.file(place))
                .env(format!("ANVAY_{name}_S3_REGION"), "eu-test-1")
                .env(format!("ANVAY_{name}_S3_ENDPOINT"), &self.running.address);
        }
    }
}

/// The key and the token with this number.
fn of(place: &str, number: usize) -> (String, String) {
    (format!("{place}-id-{number}"), format!("{place}-session-{number}"))
}

/// A change of access, which the ledger has to get.
fn grant(disks: &Disks, tenant: &str, number: usize) {
    let scope = format!("org:shop/dept:d{number}");
    let args = ["grant", "--tenant", tenant, "--actor", "agent:a", "--scope", &scope];
    succeeded(&access(disks, "data", &[&args[..], &["--action", "recall"]].concat()));
}

fn new_tenant(disks: &Disks) -> String {
    let made: Value =
        serde_json::from_str(&succeeded(&access(disks, "data", &["new-tenant"]))).unwrap();
    made["tenant"].as_str().unwrap().to_owned()
}

fn is_stored(state: &Value) -> bool {
    state["pending"]["changes"] == 0
}

/// A change is stored a moment before the last failure is taken back.
fn works_again(state: &Value) -> bool {
    is_stored(state) && state["failures"]["ledger"].is_null()
}

/// Whether each event is in the store that a restore of this checkpoint makes.
async fn assert_restored(disks: &Disks, checkpoint: &str, there: &[&str], not: &[&str]) {
    let new = format!("restored-{checkpoint}");
    let mut restore = disks.tool("restore", &new);
    succeeded(
        &disks.set_folders(&mut restore).args(["--checkpoint", checkpoint]).output().unwrap(),
    );
    let server = Server::spawn(disks.server(&new));
    for (events, status) in [(there, 200), (not, 404)] {
        for event in events {
            assert_eq!(lookup(&server.base, TOKEN, event).await.status(), status);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn v12d_01_02_05_keys_in_files_can_change_at_any_time() {
    let disks = Disks::new();
    let role = Role::new(&disks);
    role.change_all(0);
    let server = Server::spawn(role.server("data"));
    let tenant = new_tenant(&disks);
    disks.until("data", |state| is_stored(state) && state["newest_checkpoint"].is_string()).await;
    let mut rounds = Vec::new();
    for number in 1..=KEY_CHANGES {
        let before = role.bucket.refused();
        role.change("ledger", number);
        role.change("mark", number);
        let began = Instant::now();
        grant(&disks, &tenant, number);
        let state = disks
            .until("data", |state| is_stored(state) || began.elapsed() > Duration::from_secs(10));
        let stored = is_stored(&state.await);
        let took = began.elapsed().as_secs_f64() * 1_000.0;
        rounds.push(json!([took, stored, role.bucket.refused() - before]));
    }
    // And while a large file is on its way.
    for number in 0..40 {
        let mut large = body(&format!("large-{number}"), "");
        large["content"]["text"] = json!(format!("{number} ").repeat(200_000));
        assert_eq!(capture(&server.base, TOKEN, &large).await.status(), 202);
    }
    let before = role.bucket.refused();
    let sent = || role.bucket.asked().iter().filter(|(_, bucket)| bucket == "checkpoints").count();
    let mut backup = disks.tool("backup", "data").spawn().unwrap();
    let (mut number, mut last, end) = (0, sent(), Instant::now() + SOON);
    while backup.try_wait().unwrap().is_none() {
        assert!(Instant::now() < end, "{}", disks.log());
        // Keys are replaced before they end, and by now no request with those before is left.
        if sent() > last + 3 {
            number += 1;
            role.renew("checkpoints", number);
            last = sent();
        }
        sleep(Duration::from_millis(1)).await;
    }
    made(&backup.wait_with_output().unwrap());
    assert!(number >= 3, "{number}");
    assert_eq!(role.bucket.refused(), before);

    let asked: BTreeSet<_> = role.bucket.asked().into_iter().collect();
    for (id, bucket) in &asked {
        assert!(id.starts_with(&format!("{bucket}-id-")), "{id} for {bucket}");
    }
    assert!(PLACES.iter().all(|(_, place)| asked.iter().any(|(_, bucket)| bucket == place)));
    let column = |at: usize| rounds.iter().map(move |round| round[at].clone());
    let metrics = json!({
        "key_changes": rounds.len(),
        "key_requests_refused": column(2).filter_map(|refused| refused.as_u64()).sum::<u64>(),
        "key_changes_not_stored": column(1).filter(|stored| *stored != json!(true)).count(),
        "key_max_pending_ms": column(0).filter_map(|took| took.as_f64()).fold(0.0, f64::max),
    });
    let report = json!({ "metrics": metrics, "key_changes": rounds });
    write_metrics(&disks.at("."), "v12d-metrics.json", &report);
    assert_eq!(metrics["key_requests_refused"], 0, "{metrics}");
    assert_eq!(metrics["key_changes_not_stored"], 0, "{metrics}");

    // Keys that nothing takes. The service says them in its answer.
    role.bucket.take_only("mark", &[]);
    grant(&disks, &tenant, 0);
    let state = disks.until("data", |state| state["failures"]["ledger"].is_object()).await;
    let told = state.to_string() + &disks.log();
    assert!(told.contains("ExpiredToken") && told.contains("[hidden]"), "{told}");
    for secret in ["-id-", "-secret-", "-session-"] {
        assert!(!told.contains(secret), "{told}");
    }
    assert_eq!(state["pending"]["changes"], 1);
    role.change("mark", KEY_CHANGES + 1);
    disks.until("data", works_again).await;

    // A key as a number, which a parser would name, and as the name of something else.
    let wrong = r#"{"AccessKeyId": 7351946, "SecretAccessKey": "a", "q8Zr2Hf4": []}"#;
    fs::write(role.file("ledger"), wrong).unwrap();
    grant(&disks, &tenant, KEY_CHANGES + 1);
    let state = disks.until("data", is_stored).await;
    let told = state.to_string() + &disks.log();
    assert!(told.contains("the last keys are used on"), "{told}");
    assert!(!told.contains("7351946") && !told.contains("q8Zr2Hf4"), "{told}");
}

#[tokio::test(flavor = "multi_thread")]
async fn v12d_03_a_server_starts_before_its_keys_are_there() {
    let usable = json!({ "AccessKeyId": "a", "SecretAccessKey": 7 }).to_string();
    for broken in [None, Some(""), Some("{\"AccessKeyId\":"), Some("[7]"), Some(&*usable)] {
        let disks = Disks::new();
        let role = Role::new(&disks);
        let set = |text: &str| {
            for (_, place) in PLACES {
                fs::write(role.file(place), text).unwrap();
            }
        };
        if let Some(text) = broken {
            set(text);
        }
        let server = Server::spawn(role.server("data"));
        let tenant = new_tenant(&disks);
        let why = |state: &Value| state["failures"]["ledger"]["why"].as_str().map(str::to_owned);
        let state = disks.until("data", |state| why(state).is_some()).await;
        assert!(why(&state).unwrap().contains("keys"), "{state}");
        assert!(state["pending"]["changes"].as_u64().unwrap() > 0);
        role.change_all(1);
        disks.until("data", is_stored).await;

        // The last good ones go on until others are there, which then count.
        match broken {
            Some(text) => set(text),
            None => PLACES.iter().for_each(|(_, place)| fs::remove_file(role.file(place)).unwrap()),
        }
        grant(&disks, &tenant, 1);
        disks.until("data", is_stored).await;
        assert!(disks.log().contains("the last keys are used on"));
        role.change_all(2);
        grant(&disks, &tenant, 2);
        disks.until("data", is_stored).await;
        assert!(role.bucket.asked().contains(&("ledger-id-2".to_owned(), "ledger".to_owned())));
        assert_eq!(store(&server, "1").await.len(), 36);
    }
}

#[test]
fn v12d_04_keys_in_two_places_are_refused() {
    let disks = Disks::new();
    let role = Role::new(&disks);
    role.write("mark", 1);
    let start = |change: &dyn Fn(&mut Command)| {
        let mut command = role.server("data");
        change(&mut command);
        command.stderr(Stdio::piped()).output().unwrap()
    };
    for name in ["ACCESS_KEY_ID", "SECRET_ACCESS_KEY", "SESSION_TOKEN"] {
        let said = refused(&start(&|command| {
            command.env(format!("ANVAY_MARK_S3_{name}"), "q8Zr2Hf4");
        }));
        assert!(said.contains("both in a file") && !said.contains("q8Zr2Hf4"), "{said}");
    }
    let said = refused(&start(&|command| {
        command.env_remove("ANVAY_MARK_S3_REGION");
    }));
    assert!(said.contains("region"), "{said}");
    assert!(!disks.at("data").exists());
}

fn ask_running(disks: &Disks, command: &BackupCommand) -> Value {
    ask_server(&disks.at("data"), command).unwrap().unwrap()
}

/// The ID of the checkpoint for a request.
async fn made_for(disks: &Disks, look: &BackupCommand) -> String {
    let end = Instant::now() + SOON;
    loop {
        let asked = ask_running(disks, look);
        if let Some(id) = asked["made"]["id"].as_str() {
            return id.to_owned();
        }
        assert!(asked == "waiting" && Instant::now() < end, "{asked}");
        sleep(PAUSE).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn v12d_06_07_a_checkpoint_has_all_from_before_the_command() {
    let disks = Disks::new();
    let (server, first) = disks.with_checkpoint().await;
    let tenant = new_tenant(&disks);
    disks.until("data", is_stored).await;
    let under_way = |state: &Value| state["checkpoint_under_way_since"].is_string();
    // A checkpoint waits for the ledger before it copies anything, so this one stays under way.
    disks.take_away("ledger");
    grant(&disks, &tenant, 1);
    let alone = disks.tool("backup", "data").spawn().unwrap();
    disks.until("data", under_way).await;
    // The server goes on, and others ask, each with an event of its own from before.
    let mut events = vec![first];
    let mut waiting = Vec::new();
    for number in 0..4 {
        events.push(store(&server, &format!("meanwhile-{number}")).await);
        // Not as commands, since nothing would show when the server has taken those.
        let request = ask_running(&disks, &BackupCommand::BackUp);
        waiting.push(BackupCommand::Look(serde_json::from_value(request).unwrap()));
    }
    assert!(waiting.iter().all(|look| ask_running(&disks, look) == "waiting"));
    assert!(under_way(&disks.state("data")));
    disks.bring_back("ledger");
    // It can name the next one, if that is there too when it looks: it has all of this one.
    made(&alone.wait_with_output().unwrap());
    let mut ids = BTreeSet::new();
    for look in &waiting {
        ids.insert(made_for(&disks, look).await);
    }
    assert_eq!(ids.len(), 1, "those that wait together share one: {ids:?}");
    // The first of all, the one that was under way, and another one for those that came later.
    assert_eq!(disks.checkpoints().len(), 3);
    let after = store(&server, "after").await;

    drop(server);
    fs::remove_dir_all(disks.at("data")).unwrap();
    let there: Vec<_> = events.iter().map(String::as_str).collect();
    assert_restored(&disks, ids.first().unwrap(), &there, &[&after]).await;
}

/// Keys that may write and not delete must not keep a service from making one.
#[tokio::test(flavor = "multi_thread")]
async fn a_checkpoint_counts_although_older_ones_stay() {
    let disks = Disks::new();
    let mut command = disks.server("data");
    command.env("ANVAY_BACKUP_KEEP", "1");
    let _server = Server::spawn(command);
    let state = disks.until("data", |state| state["newest_checkpoint"].is_string()).await;
    let old = disks.checkpoints().first().unwrap().clone();
    let old = files(&disks.place("checkpoints"))
        .into_iter()
        .find(|file| file.ends_with("manifest.json") && file.to_str().unwrap().contains(&old));
    let folder = old.unwrap().parent().unwrap().to_owned();
    let set = |mode| fs::set_permissions(&folder, fs::Permissions::from_mode(mode)).unwrap();
    set(0o500);
    let output = disks.tool("backup", "data").output().unwrap();
    let new = disks.state("data");
    set(0o700);
    made(&output);
    assert!(String::from_utf8_lossy(&output.stderr).contains("could not be deleted"));
    assert!(new["failures"]["deletion"].is_object() && new["failures"]["checkpoint"].is_null());
    assert_ne!(new["newest_checkpoint"], state["newest_checkpoint"]);
    made(&disks.tool("backup", "data").output().unwrap());
    assert_eq!(disks.state("data")["failures"]["deletion"], Value::Null);
    assert_eq!(disks.checkpoints().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn v12d_08_09_a_failure_is_told_and_the_next_command_does_not_wait() {
    let disks = Disks::new();
    let (server, _) = disks.with_checkpoint().await;
    let state = disks.state("data");
    assert_eq!(
        state["failures"],
        json!({ "checkpoint": null, "deletion": null, "ledger": null, "mark": null })
    );
    assert_eq!((&state["waits_for_mark"], is_stored(&state)), (&json!(false), true));
    assert!(state["newest_checkpoint_age_seconds"].as_u64().unwrap() < 60, "{state}");
    assert!(state["last_confirmed"].is_string() && state["pending"]["since"].is_null(), "{state}");

    disks.take_away("checkpoints");
    let said = refused(&disks.tool("backup", "data").output().unwrap());
    assert!(said.contains("the place for checkpoints cannot be used"), "{said}");
    let state = disks.state("data");
    assert!(state["failures"]["checkpoint"]["at"].is_string(), "{state}");
    assert!(said.contains(state["failures"]["checkpoint"]["why"].as_str().unwrap()), "{said}");
    let event = store(&server, "meanwhile").await;
    disks.bring_back("checkpoints");
    // By itself it would try again after five minutes.
    let began = Instant::now();
    let id = made(&disks.tool("backup", "data").output().unwrap());
    assert!(began.elapsed() < SOON);
    assert_eq!(disks.state("data")["failures"]["checkpoint"], Value::Null);

    disks.take_away("ledger");
    let sent = json!({ "scope": SCOPE, "event_ids": [event] });
    let erase = reqwest::Client::new().post(format!("{}/v1/events/erase", server.base));
    assert_eq!(erase.bearer_auth(TOKEN).json(&sent).send().await.unwrap().status(), 202);
    let state = disks.until("data", |state| state["failures"]["ledger"].is_object()).await;
    assert_eq!(state["pending"]["changes"], 1);
    assert!(state["pending"]["since"].is_string(), "{state}");
    disks.bring_back("ledger");
    disks.until("data", works_again).await;
    drop(server);
    assert_restored(&disks, &id, &[], &[&event]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn v12d_09_the_state_says_what_is_missing() {
    let disks = Disks::new();
    let state = || disks.tool("backup-state", "data").output().unwrap();
    assert!(refused(&state()).contains("no server runs on this folder"));
    assert!(!disks.at("data").exists());
    let without = |names: &[&str]| {
        let mut command = disks.server("data");
        for name in names {
            command.env_remove(format!("ANVAY_{name}_URL"));
        }
        Server::spawn(command)
    };
    let server = without(&["BACKUP", "LEDGER", "MARK"]);
    for name in ["backup", "backup-state"] {
        let said = refused(&disks.tool(name, "data").output().unwrap());
        assert!(said.contains("stores nothing outside"), "{said}");
    }
    drop(server);
    let server = without(&["BACKUP"]);
    let said = refused(&disks.tool("backup", "data").output().unwrap());
    assert!(said.contains("makes no checkpoints"), "{said}");
    let state = disks.until("data", is_stored).await;
    assert_eq!(state["makes_checkpoints"], false);
    assert_eq!(state["newest_checkpoint"], Value::Null);
    assert_eq!(state["newest_checkpoint_age_seconds"], Value::Null);
    drop(server);

    // With a place for them, and none there yet.
    disks.take_away("checkpoints");
    let _server = Server::spawn(disks.server("data"));
    let state = disks.until("data", |state| state["failures"]["checkpoint"].is_object()).await;
    assert_eq!(state["makes_checkpoints"], true);
    assert_eq!(state["newest_checkpoint"], Value::Null);
}

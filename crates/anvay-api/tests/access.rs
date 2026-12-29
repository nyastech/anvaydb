//! Managing access with the real program, as an operator does it.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod support;

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

use anvay_core::Timestamp;
use reqwest::Client;
use serde_json::{Value, json};
use support::{ACTOR, SCOPE, Server, TOKEN, assert_error, body, capture, command, lookup};

const OTHER_SCOPE: &str = "org:demo/dept:sales/agent:prospector-2";

fn tool(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_anvaydb"));
    command.args(["access", "--data-dir"]).arg(dir).args(args);
    command
}

/// What the command printed, or what it said when it was refused.
fn access(dir: &Path, args: &[&str]) -> Result<Value, String> {
    let output = tool(dir, args).output().unwrap();
    if output.status.success() {
        Ok(serde_json::from_slice(&output.stdout).unwrap())
    } else {
        assert_eq!(output.stdout.len(), 0);
        Err(String::from_utf8(output.stderr).unwrap())
    }
}

fn refused(dir: &Path, args: &[&str], why: &str) {
    let before = access(dir, &["list"]).unwrap();
    let said = access(dir, args).unwrap_err();
    assert!(said.contains(why), "{args:?}: {said}");
    assert_eq!(access(dir, &["list"]).unwrap(), before, "{args:?}");
}

fn text(value: &Value, name: &str) -> String {
    value[name].as_str().unwrap().to_owned()
}

/// A store with one tenant, made as an operator would.
fn new_store(dir: &Path) -> Server {
    let server = Server::spawn(command(dir));
    access(dir, &["new-tenant"]).unwrap();
    server
}

const fn grant<'a>(actor: &'a str, actions: &'a str) -> [&'a str; 7] {
    ["grant", "--actor", actor, "--scope", SCOPE, "--action", actions]
}

fn token(dir: &Path, actor: &str) -> String {
    text(&access(dir, &["issue", "--actor", actor]).unwrap(), "token")
}

fn after(wait: Duration) -> String {
    let since = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap() + wait;
    let at = Timestamp::from_micros(i64::try_from(since.as_micros()).unwrap());
    at.to_rfc3339().unwrap()
}

async fn status(base: &str, token: &str, key: &str) -> u16 {
    capture(base, token, &body(key, "a")).await.status().as_u16()
}

#[tokio::test]
async fn v02c_01_an_actor_can_do_exactly_what_was_granted() {
    let dir = tempfile::tempdir().unwrap();
    let server = new_store(dir.path());
    refused(dir.path(), &["issue", "--actor", ACTOR], "no grant");
    let given = access(dir.path(), &grant(ACTOR, "capture,lookup")).unwrap();
    assert_eq!(given["granted"], 2);
    let token = token(dir.path(), ACTOR);
    let stored = capture(&server.base, &token, &body("k", "a")).await;
    let id = support::event_id(stored).await;
    assert_eq!(lookup(&server.base, &token, &id).await.status(), 200);
    let mut elsewhere = body("k", "a");
    elsewhere["scope"] = json!(OTHER_SCOPE);
    assert_error(capture(&server.base, &token, &elsewhere).await, 403, "FORBIDDEN").await;
    let recall = Client::new().post(format!("{}/v1/recall", server.base)).bearer_auth(&token);
    let recall = recall.json(&json!({ "scope": SCOPE, "query": "a" })).send().await.unwrap();
    assert_error(recall, 403, "FORBIDDEN").await;
}

#[tokio::test]
async fn v02c_02_the_commands_do_the_same_with_and_without_a_server() {
    let dir = tempfile::tempdir().unwrap();
    let server = new_store(dir.path());
    access(dir.path(), &grant(ACTOR, "capture")).unwrap();
    let first = token(dir.path(), ACTOR);
    assert_eq!(status(&server.base, &first, "1").await, 202);
    let shown = access(dir.path(), &["list"]).unwrap();
    // There are no backups.
    assert_eq!(shown["pending"], Value::Null);
    assert!(server.terminate(Duration::from_secs(20)).unwrap().success());

    assert!(!dir.path().join("access.sock").exists());
    assert_eq!(access(dir.path(), &["list"]).unwrap(), shown);
    let second = token(dir.path(), ACTOR);
    let id = &shown["tenants"][0]["credentials"][0]["credential"];
    access(dir.path(), &["revoke", "--credential", id.as_str().unwrap()]).unwrap();

    let server = Server::spawn(command(dir.path()));
    assert_eq!(status(&server.base, &first, "2").await, 401);
    assert_eq!(status(&server.base, &second, "2").await, 202);
}

#[test]
fn a_path_too_long_for_a_socket_works_while_the_server_is_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("a".repeat(120));
    let server = Server::spawn(command(&data));
    let said = access(&data, &["new-tenant"]).unwrap_err();
    assert!(said.contains("stop it first"), "{said}");
    assert!(server.terminate(Duration::from_secs(20)).unwrap().success());
    access(&data, &["new-tenant"]).unwrap();
    access(&data, &grant(ACTOR, "capture")).unwrap();
}

#[test]
fn a_link_to_the_socket_of_another_store_is_not_followed() {
    let (one, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let server = new_store(one.path());
    assert!(server.terminate(Duration::from_secs(20)).unwrap().success());
    let _other = new_store(other.path());
    let link = one.path().join("access.sock");
    std::os::unix::fs::symlink(other.path().join("access.sock"), link).unwrap();
    let made = access(one.path(), &["new-tenant"]).unwrap();
    let has = |dir: &Path| {
        let shown = access(dir, &["list"]).unwrap();
        shown["tenants"].as_array().unwrap().iter().any(|each| each["tenant"] == made["tenant"])
    };
    assert!(has(one.path()) && !has(other.path()));
}

#[test]
fn a_token_that_could_not_be_shown_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let _server = new_store(dir.path());
    access(dir.path(), &grant(ACTOR, "capture")).unwrap();
    let full = std::fs::OpenOptions::new().write(true).open("/dev/full").unwrap();
    let output = tool(dir.path(), &["issue", "--actor", ACTOR]).stdout(full).output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8(output.stderr).unwrap().contains("this was done"));
    let shown = access(dir.path(), &["list"]).unwrap();
    assert_eq!(shown["tenants"][0]["credentials"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn v02c_04_only_what_was_withdrawn_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let server = new_store(dir.path());
    let both = [&grant(ACTOR, "capture,lookup")[..], &["--scope", OTHER_SCOPE]].concat();
    access(dir.path(), &both).unwrap();
    access(dir.path(), &grant("agent:other", "capture")).unwrap();
    let (mine, other) = (token(dir.path(), ACTOR), token(dir.path(), "agent:other"));
    let send = async |token: &str, scope: &str| {
        let mut sent = body(&format!("{token}{scope}"), "a");
        sent["scope"] = json!(scope);
        let request = Client::new().post(format!("{}/v1/experience?wait=captured", server.base));
        request.bearer_auth(token).json(&sent).send().await.unwrap().status().as_u16()
    };
    assert_eq!(send(&mine, SCOPE).await, 202);
    access(dir.path(), &["withdraw", "--actor", ACTOR, "--scope", SCOPE, "--action", "capture"])
        .unwrap();
    assert_eq!(send(&mine, SCOPE).await, 403);
    assert_eq!((send(&mine, OTHER_SCOPE).await, send(&other, SCOPE).await), (202, 202));

    let removed = access(dir.path(), &["remove", "--actor", ACTOR]).unwrap();
    assert_eq!(
        (&removed["credentials_withdrawn"], &removed["grants_withdrawn"]),
        (&json!(1), &json!(3))
    );
    assert_eq!((send(&mine, OTHER_SCOPE).await, send(&other, SCOPE).await), (401, 202));
    // A new token alone gives nothing back.
    refused(dir.path(), &["issue", "--actor", ACTOR], "no grant");
}

#[tokio::test]
async fn v02c_05_access_ends_at_its_time() {
    let dir = tempfile::tempdir().unwrap();
    let server = new_store(dir.path());
    let past = after(Duration::ZERO);
    refused(dir.path(), &[&grant(ACTOR, "capture")[..], &["--until", &past]].concat(), "passed");
    access(dir.path(), &grant(ACTOR, "capture")).unwrap();
    access(dir.path(), &grant("agent:other", "capture")).unwrap();
    refused(dir.path(), &["issue", "--actor", ACTOR, "--until", &past], "passed");
    let soon = after(Duration::from_secs(8));
    access(dir.path(), &[&grant(ACTOR, "capture")[..], &["--until", &soon]].concat()).unwrap();
    let granted = token(dir.path(), ACTOR);
    let ends = access(dir.path(), &["issue", "--actor", "agent:other", "--until", &soon]).unwrap();
    let ends = text(&ends, "token");
    let send = async |token: &str, key: &str| {
        let request = Client::new().post(format!("{}/v1/experience", server.base));
        request.bearer_auth(token).json(&body(key, "a")).send().await.unwrap().status().as_u16()
    };
    assert_eq!((send(&granted, "1").await, send(&ends, "2").await), (202, 202));
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert_eq!((send(&granted, "3").await, send(&ends, "4").await), (403, 401));
}

#[test]
fn v02c_06_07_what_is_wrong_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let said = access(dir.path(), &["new-tenant"]).unwrap_err();
    assert!(said.contains("no store"), "{said}");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);

    let _server = Server::spawn(command(dir.path()));
    refused(dir.path(), &grant(ACTOR, "capture"), "no tenant yet");
    access(dir.path(), &["new-tenant"]).unwrap();
    access(dir.path(), &grant(ACTOR, "capture")).unwrap();
    let nobody = "00000000-0000-7000-8000-000000000000";
    refused(dir.path(), &[&grant(ACTOR, "capture")[..], &["--tenant", nobody]].concat(), "no such");
    refused(dir.path(), &["list", "--tenant", nobody], "no such");
    refused(dir.path(), &["revoke", "--credential", "0123456789abcdef"], "no such");
    refused(dir.path(), &["remove", "--actor", "agent:unknown"], "no such");
    for (actor, scope, action) in [
        ("prospector", SCOPE, "capture"),
        (ACTOR, "org:demo//x", "capture"),
        (ACTOR, SCOPE, "everything"),
    ] {
        let args = ["grant", "--actor", actor, "--scope", scope, "--action", action];
        refused(dir.path(), &args, "invalid value");
    }
    refused(dir.path(), &grant(ACTOR, ""), "a value is required");
    let tomorrow = [&grant(ACTOR, "capture")[..], &["--until", "tomorrow"]].concat();
    refused(dir.path(), &tomorrow, "2027-01-31T00:00:00Z");
    // The first of these is there, the second is not.
    let withdraw = ["withdraw", "--actor", ACTOR, "--scope", SCOPE, "--action", "capture,erase"];
    refused(dir.path(), &withdraw, "no such");

    access(dir.path(), &["new-tenant"]).unwrap();
    refused(dir.path(), &grant(ACTOR, "capture"), "name one of the tenants");
}

/// The files that have these bytes.
fn with(folder: &Path, wanted: &str) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(folder).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            found.extend(with(&entry.path(), wanted));
        } else if entry.file_type().unwrap().is_file() {
            let content = std::fs::read(entry.path()).unwrap();
            if content.windows(wanted.len()).any(|bytes| bytes == wanted.as_bytes()) {
                found.push(entry.path());
            }
        }
    }
    found
}

#[tokio::test]
async fn v02c_08_a_token_is_shown_only_once() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let data = dir.path().join("data");
    let mut start = command(&data);
    start.env("RUST_LOG", "trace").stderr(std::fs::File::create(&log).unwrap());
    let server = Server::spawn(start);
    access(&data, &["new-tenant"]).unwrap();
    access(&data, &grant(ACTOR, "capture")).unwrap();
    let output = tool(&data, &["issue", "--actor", ACTOR]).output().unwrap();
    let token = text(&serde_json::from_slice(&output.stdout).unwrap(), "token");
    let secret = token.strip_prefix("anvay_").unwrap();
    assert!(secret.len() == 64 && secret.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(output.stderr.len(), 0);
    assert_eq!(status(&server.base, &token, "k").await, 202);
    assert!(server.terminate(Duration::from_secs(20)).unwrap().success());
    // The search does find what is stored.
    assert_ne!(with(dir.path(), ACTOR).len(), 0);
    assert_eq!(with(dir.path(), secret), Vec::<std::path::PathBuf>::new());
    let shown = access(&data, &["list"]).unwrap();
    assert!(!shown.to_string().contains(secret));
    // Its name can be found from the token, to withdraw one that has leaked.
    let id = anvay_storage::Store::credential_id(&token);
    assert_eq!(shown["tenants"][0]["credentials"][0]["credential"], json!(id));
}

#[test]
fn v02c_09_the_access_of_the_demo_is_shown_but_not_changed() {
    let dir = tempfile::tempdir().unwrap();
    let _server = Server::start(dir.path());
    let shown = access(dir.path(), &["list"]).unwrap();
    let demo = &shown["tenants"][0];
    assert_eq!((&demo["demo"], demo["grants"].as_array().unwrap().len()), (&json!(true), 7));
    let id = text(demo, "tenant");
    refused(dir.path(), &["remove", "--actor", ACTOR, "--tenant", &id], "demo profile");
    refused(dir.path(), &["remove", "--actor", ACTOR], "no tenant yet");
    refused(
        dir.path(),
        &[&grant(ACTOR, "promote")[..], &["--tenant", &id]].concat(),
        "demo profile",
    );
}

#[tokio::test]
async fn v02c_11_a_killed_server_leaves_no_socket_in_the_way() {
    let dir = tempfile::tempdir().unwrap();
    let server = new_store(dir.path());
    access(dir.path(), &grant(ACTOR, "capture")).unwrap();
    // A second one does not take the socket of the first.
    assert!(!command(dir.path()).status().unwrap().success());
    let first = token(dir.path(), ACTOR);
    drop(server);
    assert!(dir.path().join("access.sock").exists());
    let second = token(dir.path(), ACTOR);
    let server = Server::spawn(command(dir.path()));
    let third = token(dir.path(), ACTOR);
    for (key, token) in [("1", first), ("2", second), ("3", third)] {
        assert_eq!(status(&server.base, &token, key).await, 202);
    }
}

#[test]
fn v02c_12_a_withdrawal_can_be_repeated() {
    let dir = tempfile::tempdir().unwrap();
    let _server = new_store(dir.path());
    access(dir.path(), &grant(ACTOR, "capture")).unwrap();
    let id = text(&access(dir.path(), &["issue", "--actor", ACTOR]).unwrap(), "credential");
    for args in [
        &["revoke", "--credential", &id][..],
        &["withdraw", "--actor", ACTOR, "--scope", SCOPE, "--action", "capture"],
        &["remove", "--actor", ACTOR],
    ] {
        access(dir.path(), args).unwrap();
        let once = access(dir.path(), &["list"]).unwrap();
        access(dir.path(), args).unwrap();
        assert_eq!(access(dir.path(), &["list"]).unwrap(), once);
    }
}

/// Waits until a restore would know every change.
async fn until_stored(dir: &Path) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while access(dir, &["list"]).unwrap()["pending"] != 0 {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn v02c_13_a_restored_store_has_the_access_as_it_was_last() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let places = ["BACKUP", "LEDGER", "MARK"].map(|name| {
        let folder = dir.path().join(name);
        std::fs::create_dir(&folder).unwrap();
        (format!("ANVAY_{name}_URL"), format!("file://{}", folder.display()))
    });
    let start = |folder: &Path| {
        let mut server = command(folder);
        server.envs(places.clone());
        Server::spawn(server)
    };
    let run = |name: &str, folder: &Path| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_anvaydb"));
        command.args([name, "--data-dir"]).arg(folder).envs(places.clone());
        assert!(command.status().unwrap().success());
    };
    let server = start(&data);
    access(&data, &["new-tenant"]).unwrap();
    access(&data, &grant(ACTOR, "capture")).unwrap();
    let old = access(&data, &["issue", "--actor", ACTOR]).unwrap();
    assert!(server.terminate(Duration::from_secs(20)).unwrap().success());
    run("backup", &data);
    // After the checkpoint, so only the ledger has these.
    access(&data, &["revoke", "--credential", &text(&old, "credential")]).unwrap();
    let new = token(&data, ACTOR);
    let known = access(&data, &["list"]).unwrap();
    assert_eq!(known["pending"], 2);
    let server = start(&data);
    until_stored(&data).await;
    assert!(server.terminate(Duration::from_secs(20)).unwrap().success());

    let restored = dir.path().join("restored");
    run("restore", &restored);
    assert_eq!(access(&restored, &["list"]).unwrap()["tenants"], known["tenants"]);
    let server = start(&restored);
    assert_eq!(status(&server.base, &text(&old, "token"), "1").await, 401);
    assert_eq!(status(&server.base, &new, "1").await, 202);
    assert_eq!(status(&server.base, TOKEN, "1").await, 401);
}

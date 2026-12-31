//! Access that a service sets up which runs the server for others, with tokens of its own.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod support;

use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime};

use anvay_core::Timestamp;
use serde_json::{Value, json};
use support::{ACTOR, SCOPE, Server, body, capture, command, event_id, lookup};

const OTHER_SCOPE: &str = "org:demo/dept:sales/agent:other";

fn run(dir: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_anvaydb"));
    command.args(["access", "--data-dir"]).arg(dir.join("data")).args(args).output().unwrap()
}

fn access(dir: &Path, args: &[&str]) -> Result<Value, String> {
    let Output { status, stdout, stderr } = run(dir, args);
    if status.success() {
        Ok(serde_json::from_slice(&stdout).unwrap())
    } else {
        Err(String::from_utf8(stderr).unwrap())
    }
}

/// Nothing changes, and the message says why.
fn refused(dir: &Path, args: &[&str], why: &str) {
    let before = access(dir, &["list"]).unwrap();
    let said = access(dir, args).unwrap_err();
    assert!(said.contains(why), "{args:?}: {said}");
    assert_eq!(access(dir, &["list"]).unwrap(), before, "{args:?}");
}

/// A random token, and the file that it is given in.
fn given(dir: &Path, label: char) -> (String, PathBuf) {
    let mut random = [[0; 16]; 2];
    let mut source = File::open("/dev/urandom").unwrap();
    for half in &mut random {
        source.read_exact(half).unwrap();
    }
    let [first, second] = random.map(u128::from_be_bytes);
    let token = format!("anvay_{first:032x}{second:032x}");
    let file = dir.join(format!("token-{label}"));
    std::fs::write(&file, format!("{token}\n")).unwrap();
    (token, file)
}

fn bootstrap<'a>(file: &'a Path, actor: &'a str, scope: &'a str) -> [&'a str; 9] {
    let file = file.to_str().unwrap();
    let actions = "capture,lookup";
    ["bootstrap", "--actor", actor, "--scope", scope, "--action", actions, "--token-file", file]
}

fn replace<'a>(old: &'a str, file: &'a Path) -> [&'a str; 5] {
    ["replace", "--credential", old, "--token-file", file.to_str().unwrap()]
}

fn name(answer: &Value) -> String {
    answer["credential"].as_str().unwrap().to_owned()
}

fn start(dir: &Path) -> Server {
    Server::spawn(command(&dir.join("data")))
}

fn stop(server: Server) {
    assert!(server.terminate(Duration::from_secs(20)).unwrap().success());
}

async fn status(server: &Server, token: &str, key: &str) -> u16 {
    capture(&server.base, token, &body(key, "a")).await.status().as_u16()
}

fn soon(wait: Duration) -> String {
    let since = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap() + wait;
    let at = Timestamp::from_micros(i64::try_from(since.as_micros()).unwrap());
    at.to_rfc3339().unwrap()
}

#[tokio::test]
async fn v12c_09_one_step_sets_up_a_new_store() {
    for while_stopped in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (token, file) = given(dir.path(), 'a');
        let first = start(dir.path());
        assert_eq!(status(&first, &token, "k").await, 401);
        let set_up = || access(dir.path(), &bootstrap(&file, ACTOR, SCOPE)).unwrap();
        let (done, server) = if while_stopped {
            stop(first);
            (set_up(), start(dir.path()))
        } else {
            (set_up(), first)
        };
        let id = event_id(capture(&server.base, &token, &body("k", "a")).await).await;
        assert_eq!(lookup(&server.base, &token, &id).await.status(), 200);
        let mut elsewhere = body("k", "a");
        elsewhere["scope"] = json!(OTHER_SCOPE);
        assert_eq!(capture(&server.base, &token, &elsewhere).await.status(), 403);
        let list = &access(dir.path(), &["list"]).unwrap()["tenants"];
        assert_eq!(list.as_array().unwrap().len(), 1);
        assert_eq!((&list[0]["tenant"], &list[0]["grants"][2]), (&done["tenant"], &Value::Null));
        assert_eq!(list[0]["credentials"][0]["credential"], done["credential"]);
    }
}

#[tokio::test]
async fn v12c_10_the_same_again_brings_nothing_back() {
    let dir = tempfile::tempdir().unwrap();
    let (token, file) = given(dir.path(), 'a');
    let server = start(dir.path());
    let same = bootstrap(&file, ACTOR, SCOPE);
    let answers: Vec<_> = std::thread::scope(|threads| {
        // All have started before the first is waited for.
        let mut each = Vec::new();
        for _ in 0..8 {
            each.push(threads.spawn(|| access(dir.path(), &same).unwrap()));
        }
        each.into_iter().map(|thread| thread.join().unwrap()).collect()
    });
    assert!(answers.iter().all(|answer| *answer == answers[0]));
    let withdraw = ["withdraw", "--actor", ACTOR, "--scope", SCOPE, "--action", "capture"];
    access(dir.path(), &withdraw).unwrap();
    let before = access(dir.path(), &["list"]).unwrap();
    assert_eq!(access(dir.path(), &same).unwrap(), answers[0]);
    assert_eq!(access(dir.path(), &["list"]).unwrap(), before);
    assert_eq!(before["tenants"].as_array().unwrap().len(), 1);
    assert_eq!(status(&server, &token, "k").await, 403);
}

#[test]
fn v12c_11_anything_else_is_refused_once_there_is_access() {
    let dir = tempfile::tempdir().unwrap();
    let ((_, first), (_, second)) = (given(dir.path(), 'a'), given(dir.path(), 'b'));
    let _server = start(dir.path());
    let done = access(dir.path(), &bootstrap(&first, ACTOR, SCOPE)).unwrap();
    let why = "has access already";
    // The same is known again in another order, and after the actor was given more.
    let more = ["grant", "--actor", ACTOR, "--scope", SCOPE, "--action", "recall"];
    access(dir.path(), &more).unwrap();
    let mut other = bootstrap(&first, ACTOR, SCOPE);
    other[6] = "lookup,capture,lookup";
    assert_eq!(access(dir.path(), &other).unwrap(), done);
    // Fewer or more than the first time, also if the actor has exactly those by now.
    for actions in ["capture", "lookup", "capture,lookup,recall"] {
        other[6] = actions;
        refused(dir.path(), &other, why);
    }
    refused(dir.path(), &bootstrap(&first, "agent:other", SCOPE), why);
    refused(dir.path(), &bootstrap(&second, ACTOR, SCOPE), why);
    refused(dir.path(), &bootstrap(&first, ACTOR, OTHER_SCOPE), why);
    access(dir.path(), &["revoke", "--credential", &name(&done)]).unwrap();
    refused(dir.path(), &bootstrap(&first, ACTOR, SCOPE), "was withdrawn");

    let other = tempfile::tempdir().unwrap();
    let _server = start(other.path());
    access(other.path(), &["new-tenant"]).unwrap();
    refused(other.path(), &bootstrap(&first, ACTOR, SCOPE), why);
}

#[tokio::test]
async fn v12c_12_a_new_token_does_what_the_old_one_did() {
    for has_grants in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let ((old, first), (new, second)) = (given(dir.path(), 'a'), given(dir.path(), 'b'));
        let server = start(dir.path());
        let done = access(dir.path(), &bootstrap(&first, ACTOR, SCOPE)).unwrap();
        if !has_grants {
            let all = ["--scope", SCOPE, "--action", "capture,lookup"];
            access(dir.path(), &[&["withdraw", "--actor", ACTOR][..], &all].concat()).unwrap();
        }
        let grants = access(dir.path(), &["list"]).unwrap()["tenants"][0]["grants"].clone();
        let old_name = name(&done);
        let swap = replace(&old_name, &second);
        let swapped = access(dir.path(), &swap).unwrap();
        assert_eq!(access(dir.path(), &swap).unwrap(), swapped);
        let expected = if has_grants { 202 } else { 403 };
        for token in [&old, &new] {
            assert_eq!(status(&server, token, "k").await, expected);
        }
        access(dir.path(), &["revoke", "--credential", &old_name]).unwrap();
        // The answer to the first command may have been lost until now.
        assert_eq!(access(dir.path(), &swap).unwrap(), swapped);
        assert_eq!(status(&server, &old, "k").await, 401);
        assert_eq!(status(&server, &new, "k").await, expected);
        let list = &access(dir.path(), &["list"]).unwrap()["tenants"][0];
        assert_eq!((&list["grants"], list["credentials"].as_array().unwrap().len()), (&grants, 2));
    }
}

#[tokio::test]
async fn v12c_12_v12c_13_a_new_token_ends_with_the_old_one() {
    let dir = tempfile::tempdir().unwrap();
    let files: Vec<_> =
        ['a', 'b', 'c', 'd', 'e', 'f', 'g'].map(|digit| given(dir.path(), digit)).into();
    let file = |which: usize| files[which].1.as_path();
    let server = start(dir.path());
    let first = name(&access(dir.path(), &bootstrap(file(0), ACTOR, SCOPE)).unwrap());
    let ended = Instant::now() + Duration::from_secs(10);
    let until = soon(Duration::from_secs(10));
    let short = [&replace(&first, file(1))[..], &["--until", &until]].concat();
    let second = name(&access(dir.path(), &short).unwrap());
    // With another end it is not the same.
    refused(dir.path(), &replace(&first, file(1)), "used before");
    access(dir.path(), &replace(&second, file(2))).unwrap();
    assert_eq!(status(&server, &files[2].0, "k").await, 202);
    let ends = |list: &Value| -> Vec<Value> {
        let all = list["tenants"][0]["credentials"].as_array().unwrap();
        all.iter().map(|each| each["until"].clone()).filter(|end| !end.is_null()).collect()
    };
    let ends = ends(&access(dir.path(), &["list"]).unwrap());
    assert!(ends.len() == 2 && ends[0] == ends[1], "{ends:?}");
    tokio::time::sleep_until((ended + Duration::from_secs(1)).into()).await;
    assert_eq!(status(&server, &files[2].0, "k").await, 401);
    // To say that it was done would be of no use, since it no longer works.
    refused(dir.path(), &short, "has passed");
    refused(dir.path(), &replace(&second, file(2)), "has ended");

    let why = "no working token";
    refused(dir.path(), &replace(&second, file(3)), why);
    refused(dir.path(), &replace("0123456789abcdef", file(3)), why);
    refused(dir.path(), &replace(&first, file(0)), "used before");
    // Both are for the same actor and have no end, but the second was not made for the first.
    let fifth = name(&access(dir.path(), &replace(&first, file(4))).unwrap());
    let sixth = access(dir.path(), &replace(&fifth, file(5))).unwrap();
    assert_eq!(access(dir.path(), &replace(&fifth, file(5))).unwrap(), sixth);
    refused(dir.path(), &replace(&first, file(5)), "used before");
    refused(dir.path(), &bootstrap(file(5), ACTOR, SCOPE), "has access already");
    // A new token that was withdrawn does not come back.
    let third = name(&access(dir.path(), &replace(&first, file(3))).unwrap());
    access(dir.path(), &["revoke", "--credential", &third]).unwrap();
    refused(dir.path(), &replace(&first, file(3)), "used before");
    assert_eq!(status(&server, &files[3].0, "k").await, 401);
    access(dir.path(), &["revoke", "--credential", &first]).unwrap();
    refused(dir.path(), &replace(&first, file(6)), why);
    let past = [&replace(&first, file(3))[..], &["--until", "2020-01-01T00:00:00Z"]].concat();
    refused(dir.path(), &past, "has passed");
}

/// The content of each file, however deep.
fn files_in(folder: PathBuf) -> Vec<Vec<u8>> {
    let (mut folders, mut found) = (vec![folder], Vec::new());
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap().map(Result::unwrap) {
            if entry.path().is_dir() {
                folders.push(entry.path());
            } else {
                found.push(std::fs::read(entry.path()).unwrap());
            }
        }
    }
    found
}

#[test]
fn v12c_14_a_given_token_is_nowhere() {
    let dir = tempfile::tempdir().unwrap();
    let ((first, a), (second, b)) = (given(dir.path(), 'a'), given(dir.path(), 'b'));
    let log = dir.path().join("log");
    let mut command = command(&dir.path().join("data"));
    command.stderr(Stdio::from(File::create(&log).unwrap()));
    let server = Server::spawn(command);
    let mut said = vec![run(dir.path(), &bootstrap(&a, ACTOR, SCOPE))];
    let old = name(&serde_json::from_slice(&said[0].stdout).unwrap());
    said.push(run(dir.path(), &replace(&old, &b)));
    assert!(said.iter().all(|output| output.status.success()));
    said.push(run(dir.path(), &["list"]));
    // Too short, too long, with a capital, without its beginning, and two lines.
    let digits = &first[6..];
    for wrong in [
        &first[..69],
        &format!("{first}0"),
        &format!("anvay_{}", digits.to_uppercase()),
        &format!("other_{digits}"),
        &format!("{first}\n{second}\n"),
        "",
    ] {
        std::fs::write(dir.path().join("wrong"), wrong).unwrap();
        let output = run(dir.path(), &replace(&old, &dir.path().join("wrong")));
        assert!(!output.status.success(), "{wrong}");
        said.push(output);
    }
    let missing = run(dir.path(), &replace(&old, &dir.path().join("missing")));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("missing"));
    stop(server);
    let mut seen: Vec<_> = said.into_iter().flat_map(|one| [one.stdout, one.stderr]).collect();
    seen.push(std::fs::read(&log).unwrap());
    seen.extend(files_in(dir.path().join("data")));
    // In parts, since a compressed file could have only some of it in one piece.
    let digits = [&first, &second].map(|token| &token.as_bytes()[6..]);
    let secret: HashSet<_> = digits.iter().flat_map(|digits| digits.windows(12)).collect();
    assert!(!seen.iter().any(|bytes| bytes.windows(12).any(|part| secret.contains(part))));
}

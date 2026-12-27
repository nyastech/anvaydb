//! Backups, restores and upgrades that are killed. See `verification/V11/cases.md`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use support::{Server, TOKEN, body, capture, command, event_id, lookup};

const OLD: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../anvay-storage/tests/fixtures");
const PLACES: [&str; 3] = ["checkpoints", "ledger", "mark"];
const OLD_TOKEN: &str = "synthetic-token-of-the-upgrade-tests";

fn server(data: &Path, token: &str) -> Command {
    let mut command = command(data);
    command.args(["--profile", "demo"]).env("ANVAY_DEMO_TOKEN", token);
    command
}

fn tool(name: &str, disks: &Path, data: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_anvaydb"));
    command.arg(name).arg("--data-dir").arg(data).stdout(Stdio::null()).stderr(Stdio::null());
    for (option, place) in ["backup", "ledger", "mark"].into_iter().zip(PLACES) {
        let url = format!("file://{}", disks.join(place).display());
        command.args([format!("--{option}-url"), url]);
    }
    command
}

/// Lets it run for this long. Returns whether it ended well by itself.
fn run_for(mut command: Command, time: Duration) -> bool {
    let mut child = command.spawn().unwrap();
    std::thread::sleep(time);
    let ended = child.try_wait().unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(ended.is_none_or(|status| status.success()), "{command:?}");
    ended.is_some()
}

/// Requires that it ends by itself with an error. A server that starts would go on for good.
fn assert_refused(mut command: Command) {
    let mut child = command.spawn().unwrap();
    let end = Instant::now() + Duration::from_secs(20);
    let ended = loop {
        let status = child.try_wait().unwrap();
        if status.is_some() || Instant::now() > end {
            break status;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    if ended.is_none() {
        child.kill().unwrap();
        child.wait().unwrap();
    }
    assert!(ended.is_some_and(|status| !status.success()), "a server started: {command:?}");
}

async fn is_there(server: &Server, token: &str, event: &str) -> bool {
    lookup(&server.base, token, event).await.status() == 200
}

#[tokio::test]
async fn v11_01_a_copy_that_was_cut_off_is_never_used() {
    let disks = tempfile::tempdir().unwrap();
    let at = |name: &str| -> PathBuf { disks.path().join(name) };
    for place in PLACES {
        fs::create_dir(at(place)).unwrap();
    }
    let first = Server::spawn(server(&at("data"), TOKEN));
    let event = event_id(capture(&first.base, TOKEN, &body("1", "a review")).await).await;
    drop(first);
    assert!(tool("backup", disks.path(), &at("data")).status().unwrap().success());
    let (mut cut, mut time) = (0, Duration::ZERO);
    while !run_for(tool("backup", disks.path(), &at("data")), time) {
        // What is offered now is whole, whether it is the first one or already the next.
        // From a copy, since a restore replaces the server that made it.
        let others = tempfile::tempdir().unwrap();
        let copied = Command::new("cp").arg("-a").args(PLACES.map(at)).arg(others.path()).status();
        assert!(copied.unwrap().success());
        let new = others.path().join("new");
        assert!(tool("restore", others.path(), &new).status().unwrap().success());
        assert!(is_there(&Server::spawn(server(&new, TOKEN)), TOKEN, &event).await);
        cut += 1;
        time += Duration::from_millis(4);
    }
    assert!(cut > 0, "{cut}");
    let (mut cut, mut time) = (0, Duration::ZERO);
    while !run_for(tool("restore", disks.path(), &at("again")), time) {
        let is_begun =
            ["ISOLATED", "ISOLATED.tmp"].iter().any(|name| at("again").join(name).exists());
        if is_begun {
            assert_refused(server(&at("again"), TOKEN));
        } else if at("again/FORMAT").exists() {
            break;
        }
        cut += 1;
        time += Duration::from_millis(4);
    }
    assert!(cut > 0, "{cut}");
    for data in ["again", "data"] {
        assert!(is_there(&Server::spawn(server(&at(data), TOKEN)), TOKEN, &event).await);
    }
}

#[tokio::test]
async fn v11_05_an_upgrade_can_be_killed_at_any_moment() {
    for name in ["phase-2", "phase-5", "phase-6c"] {
        let told: Value =
            serde_json::from_slice(&fs::read(format!("{OLD}/{name}.json")).unwrap()).unwrap();
        for time in (0..60).step_by(3).map(Duration::from_millis) {
            let data = tempfile::tempdir().unwrap();
            let archive = format!("{OLD}/{name}.tar.gz");
            let mut unpack = Command::new("tar");
            unpack.args(["-xzf", &archive, "-C"]).arg(data.path());
            assert!(unpack.status().unwrap().success());
            assert!(!run_for(server(data.path(), OLD_TOKEN), time));
            let server = Server::spawn(server(data.path(), OLD_TOKEN));
            // The last ones, of which two are erased. Other tests look for all.
            for event in told["events"].as_array().unwrap().iter().skip(16) {
                let is_erased = told["erased"].as_array().unwrap().contains(&event["id"]);
                let id = event["id"].as_str().unwrap();
                assert_eq!(is_there(&server, OLD_TOKEN, id).await, !is_erased, "{name} {time:?}");
            }
        }
    }
}

//! How a server that a service runs for others starts and stops, with the real executable. See
//! `verification/V12d/cases.md`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

#[path = "support/disks.rs"]
mod disks;
mod support;

use std::fs;
use std::io::Read;
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use disks::*;
use serde_json::{Value, json};
use support::{Server, TOKEN, lookup};
use tokio::time::sleep;

fn free_address() -> String {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().to_string()
}

/// A server at this address. It says nothing on stdout until it serves.
fn start(disks: &Disks, data: &str, address: &str, wait: &str) -> Child {
    let mut command = disks.server(data);
    command.env("ANVAY_LISTEN", address).env("ANVAY_WAIT_FOR_MARK", wait);
    // The address in the arguments would count more.
    let args: Vec<_> = command.get_args().map(ToOwned::to_owned).collect();
    let mut plain = Command::new(env!("CARGO_BIN_EXE_anvaydb"));
    let at = args.iter().position(|arg| arg == "--listen").unwrap();
    plain.args(args.iter().enumerate().filter(|(n, _)| !(at..at + 2).contains(n)).map(|(_, a)| a));
    plain.envs(command.get_envs().filter_map(|(name, value)| Some((name, value?))));
    plain.stdout(Stdio::piped()).stderr(fs::File::create(disks.at("log")).unwrap());
    plain.spawn().unwrap()
}

fn waiting(disks: &Disks, data: &str, address: &str) -> Child {
    start(disks, data, address, "true")
}

async fn until_it_waits(disks: &Disks, data: &str) -> Value {
    let end = Instant::now() + SOON;
    loop {
        let said = disks.tool("backup-state", data).output().unwrap();
        if let Ok(state) = serde_json::from_slice::<Value>(&said.stdout)
            && state["failures"]["mark"].is_object()
        {
            return state;
        }
        assert!(Instant::now() < end, "{}", disks.log());
        sleep(PAUSE).await;
    }
}

fn stop(child: &Child) {
    let pid = child.id().to_string();
    assert!(Command::new("kill").args(["-TERM", &pid]).status().unwrap().success());
}

#[tokio::test(flavor = "multi_thread")]
async fn v12d_10_12_a_server_that_is_not_sure_serves_nobody() {
    let disks = Disks::new();
    let (server, event) = disks.with_checkpoint().await;
    drop(server);
    disks.take_away("mark");
    let address = free_address();
    let mut child = waiting(&disks, "data", &address);
    let state = until_it_waits(&disks, "data").await;
    assert_eq!(state["waits_for_mark"], true);
    assert!(state["failures"]["mark"]["why"].as_str().unwrap().contains("the place for the mark"));
    assert!(TcpStream::connect(&address).is_err());
    let said = refused(&access(&disks, "data", &["new-tenant"]));
    assert!(said.contains("nothing was changed"), "{said}");
    assert!(refused(&disks.tool("backup", "data").output().unwrap()).contains("waits until"));
    stop(&child);
    let status = child.wait().unwrap();
    assert!(status.success(), "{status} {}", disks.log());
    assert!(!disks.at("data/access.sock").exists());

    let mut child = waiting(&disks, "data", &address);
    until_it_waits(&disks, "data").await;
    disks.bring_back("mark");
    let base = format!("http://{address}");
    let end = Instant::now() + SOON;
    while TcpStream::connect(&address).is_err() {
        assert!(Instant::now() < end, "{}", disks.log());
        sleep(PAUSE).await;
    }
    assert_eq!(lookup(&base, TOKEN, &event).await.status(), 200);
    let state = disks.state("data");
    assert_eq!(
        (&state["waits_for_mark"], &state["failures"]["mark"]),
        (&json!(false), &Value::Null)
    );
    succeeded(&access(&disks, "data", &["new-tenant"]));
    child.kill().unwrap();
    child.wait().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn v12d_11_an_old_copy_never_serves() {
    let disks = Disks::new();
    let (server, _) = disks.with_checkpoint().await;
    drop(server);
    let mut restore = disks.tool("restore", "new");
    succeeded(&disks.set_folders(&mut restore).output().unwrap());
    disks.take_away("mark");
    let address = free_address();
    let mut old = waiting(&disks, "data", &address);
    until_it_waits(&disks, "data").await;
    disks.bring_back("mark");
    let end = Instant::now() + SOON;
    let status = loop {
        assert!(TcpStream::connect(&address).is_err());
        if let Some(status) = old.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < end, "{}", disks.log());
        sleep(Duration::from_millis(1)).await;
    };
    assert!(!status.success() && disks.log().contains("another copy of this store"));
    let mut said = String::new();
    old.stdout.take().unwrap().read_to_string(&mut said).unwrap();
    assert_eq!(said, "");
}

#[tokio::test(flavor = "multi_thread")]
async fn v12d_13_an_address_that_is_taken_changes_nothing() {
    let (disks, holder) = (Disks::new(), Disks::new());
    let refuse_all = |address: &str| {
        for wait in ["false", "true"] {
            let mut command = disks.server("data");
            command.args(["--metrics-listen", address]).env("ANVAY_WAIT_FOR_MARK", wait);
            assert!(refused(&command.stderr(Stdio::piped()).output().unwrap()).contains("in use"));
            let status = start(&disks, "data", address, wait).wait().unwrap();
            assert!(!status.success() && disks.log().contains("in use"));
        }
        assert!(!disks.at("data").exists());
    };
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    refuse_all(&taken.local_addr().unwrap().to_string());
    // Also by a server that does not listen yet, which then still gets it.
    holder.take_away("mark");
    let address = free_address();
    let mut waits = waiting(&holder, "data", &address);
    until_it_waits(&holder, "data").await;
    refuse_all(&address);
    holder.bring_back("mark");
    let end = Instant::now() + SOON;
    while TcpStream::connect(&address).is_err() {
        assert!(Instant::now() < end, "{}", holder.log());
        sleep(PAUSE).await;
    }
    waits.kill().unwrap();
    waits.wait().unwrap();
}

#[test]
fn only_a_server_that_waits_for_the_mark_needs_one() {
    let disks = Disks::new();
    let without = |wait| {
        let mut command = disks.server("data");
        for (name, _) in PLACES {
            command.env_remove(format!("ANVAY_{name}_URL"));
        }
        command.env("ANVAY_WAIT_FOR_MARK", wait);
        command
    };
    let said = refused(&without("true").stderr(Stdio::piped()).output().unwrap());
    assert!(said.contains("--mark-url"), "{said}");
    assert!(!disks.at("data").exists());
    drop(Server::spawn(without("false")));
}

#[tokio::test(flavor = "multi_thread")]
async fn v12d_14_only_the_server_is_needed_to_complete_one() {
    let disks = Disks::new();
    let (server, _) = disks.with_checkpoint().await;
    // It waits for the ledger, so it cannot be done too soon.
    let pause = || {
        disks.take_away("ledger");
        succeeded(&access(&disks, "data", &["new-tenant"]));
    };
    pause();
    let mut command = disks.tool("backup", "data").spawn().unwrap();
    disks.until("data", |state| state["checkpoint_under_way_since"].is_string()).await;
    command.kill().unwrap();
    command.wait().unwrap();
    disks.bring_back("ledger");
    let end = Instant::now() + SOON;
    while disks.checkpoints().len() < 2 {
        assert!(Instant::now() < end, "{}", disks.log());
        sleep(PAUSE).await;
    }

    disks.until("data", |state| state["checkpoint_under_way_since"].is_null()).await;
    pause();
    let command = disks.tool("backup", "data").spawn().unwrap();
    disks.until("data", |state| state["checkpoint_under_way_since"].is_string()).await;
    assert!(server.terminate(SOON).expect("it ends").success());
    let said = refused(&command.wait_with_output().unwrap());
    assert!(said.contains("server ended") || said.contains("was lost"), "{said}");
}

//! Slow and expensive requests must not hold up the others.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod support;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anvay_core::{Action, Grant, Principal, ScopePath};
use anvay_storage::{Options, Store};
use reqwest::Client;
use serde_json::json;
use support::{ACTOR, SCOPE, Server, TOKEN, assert_error, body, capture, event_id, lookup, serve};
use tokio::sync::oneshot::error::TryRecvError;
use tokio::sync::oneshot::{self};
use tokio::task::JoinSet;

/// Starts one upload per capture slot, each promising a body that never comes.
fn stall_every_slot(address: &str) -> Vec<TcpStream> {
    let head = format!(
        "POST /v1/experience HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {TOKEN}\r\n\
         Content-Type: application/json\r\nContent-Length: 100\r\n\r\n"
    );
    let mut uploads: Vec<_> = (0..16).map(|_| TcpStream::connect(address).unwrap()).collect();
    for upload in &mut uploads {
        upload.write_all(head.as_bytes()).unwrap();
    }
    uploads
}

#[tokio::test]
async fn stalled_uploads_delay_captures_only_for_a_limited_time() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let address = server.base.trim_start_matches("http://");
    let first = stall_every_slot(address);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let payload = body("k", "a");
    let mut waiting = Box::pin(capture(&server.base, TOKEN, &payload));
    assert!(tokio::time::timeout(Duration::from_secs(1), &mut waiting).await.is_err());
    // Facts wait for the same slots, since they are written under the same lock.
    let fact = json!({
        "scope": SCOPE, "subject": "a", "predicate": "b", "value": 1,
        "valid": { "from": "2026-01-01T00:00:00Z" },
    });
    let request = reqwest::Client::new().post(format!("{}/v1/facts", server.base));
    let mut fact = Box::pin(request.bearer_auth(TOKEN).json(&fact).send());
    assert!(tokio::time::timeout(Duration::from_secs(1), &mut fact).await.is_err());
    // Behind two rounds of stalled uploads, a capture is refused, not queued on.
    let _second = stall_every_slot(address);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let payload = body("late", "a");
    let started = Instant::now();
    let refused = async {
        let response = capture(&server.base, TOKEN, &payload).await;
        assert_error(response, 503, "SERVER_BUSY").await;
        assert!(started.elapsed() < Duration::from_secs(17), "{:?}", started.elapsed());
    };
    // Reads have their own limit, so they are not held back.
    assert_eq!(lookup(&server.base, TOKEN, "none").await.status(), 404);
    let accepted = async { event_id(waiting.await).await };
    tokio::join!(accepted, refused);
    for mut stream in first {
        let mut status = [0; 12];
        stream.read_exact(&mut status).unwrap();
        assert_eq!(&status, b"HTTP/1.1 408");
    }
}

#[tokio::test]
async fn a_client_that_stops_reading_cannot_prevent_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let large = body("k", &"a".repeat(1_000_000));
    let id = event_id(capture(&server.base, TOKEN, &large).await).await;
    let address = server.base.trim_start_matches("http://");
    let mut idle = TcpStream::connect(address).unwrap();
    // Many replies, because the operating system buffers the first few.
    let lookup = format!(
        "GET /v1/events/{id} HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {TOKEN}\r\n\r\n"
    );
    idle.write_all(lookup.repeat(40).as_bytes()).unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let status = server.terminate(Duration::from_secs(15));
    assert!(status.expect("the server is still running").success());
    // The replacement can open the store, and the event is still there.
    let server = Server::start(dir.path());
    assert_eq!(support::lookup(&server.base, TOKEN, &id).await.status(), 200);
}

fn store_with_access(dir: &std::path::Path) -> Store {
    let store = Store::open(dir, Options::default()).unwrap();
    let tenant = store.create_tenant().unwrap();
    let principal = Principal::parse(ACTOR).unwrap();
    store.add_credential(tenant, &principal, TOKEN, None).unwrap();
    for action in [Action::Capture, Action::Lookup] {
        let (principal, scope) = (principal.clone(), ScopePath::parse(SCOPE).unwrap());
        let grant = Grant { principal, scope, action, expires_at: None, revoked: false };
        store.put_grant(tenant, &grant).unwrap();
    }
    store
}

/// Serves from one async thread of its own, shared with a ticker. Work done on
/// that thread shows up as a gap between ticks, in milliseconds. The client is on
/// another thread, since its own work would hide the server's. Ends once the
/// sender is dropped.
fn serve_with_ticker(
    store: Store,
) -> (String, Arc<AtomicU64>, oneshot::Sender<()>, std::thread::JoinHandle<()>) {
    let gap = Arc::new(AtomicU64::new(0));
    let widest = Arc::clone(&gap);
    let (send, base) = std::sync::mpsc::channel();
    let (stop, mut stopped) = oneshot::channel::<()>();
    let thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async move {
            send.send(serve(store).await).unwrap();
            while stopped.try_recv() == Err(TryRecvError::Empty) {
                let before = Instant::now();
                tokio::time::sleep(Duration::from_millis(1)).await;
                let passed = u64::try_from(before.elapsed().as_millis()).unwrap();
                widest.fetch_max(passed, Ordering::Relaxed);
            }
        });
    });
    (base.recv().unwrap(), gap, stop, thread)
}

#[tokio::test]
async fn large_bodies_are_processed_off_the_async_threads() {
    let dir = tempfile::tempdir().unwrap();
    let (base, gap, stop, thread) = serve_with_ticker(store_with_access(dir.path()));
    let numbers = vec!["1"; 400_000].join(",");
    let sent = body("k", "").to_string();
    let text = r#"{"kind":"text","text":""}"#;
    assert!(sent.contains(text), "{sent}");
    let sent = sent.replace(text, &format!(r#"{{"kind":"json","data":[{numbers}]}}"#));

    let url = format!("{base}/v1/experience");
    let post = Client::new()
        .post(url)
        .bearer_auth(TOKEN)
        .header("Content-Type", "application/json")
        .body(sent);
    let started = Instant::now();
    let id = event_id(post.send().await.unwrap()).await;
    let (writing, write_gap) = (started.elapsed(), gap.swap(0, Ordering::Relaxed));
    let started = Instant::now();
    let found = lookup(&base, TOKEN, &id).await;
    assert_eq!(found.headers()["content-type"], "application/json");
    // A cached copy would still be readable after access is revoked.
    assert_eq!(found.headers()["cache-control"], "no-store");
    assert!(found.bytes().await.unwrap().len() > 800_000);
    let (reading, read_gap) = (started.elapsed(), gap.load(Ordering::Relaxed));
    drop(stop);
    thread.join().unwrap();
    for (name, total, gap) in [("write", writing, write_gap), ("read", reading, read_gap)] {
        assert!(u128::from(gap) * 4 < total.as_millis(), "{name}: {gap} ms of {total:?}");
    }
}

/// A supervisor may stop the server as soon as it says it is listening.
#[cfg(target_os = "linux")]
#[test]
fn a_stop_signal_is_handled_once_the_address_is_announced() {
    const SIGINT_AND_SIGTERM: u64 = 1 << 1 | 1 << 14;
    let dir = tempfile::tempdir().unwrap();
    for _ in 0..20 {
        let server = Server::start(dir.path());
        let status = std::fs::read_to_string(format!("/proc/{}/status", server.id())).unwrap();
        let handled = status.lines().find_map(|line| line.strip_prefix("SigCgt:")).unwrap();
        let handled = u64::from_str_radix(handled.trim(), 16).unwrap();
        assert_eq!(handled & SIGINT_AND_SIGTERM, SIGINT_AND_SIGTERM);
        let stopped = server.terminate(Duration::from_secs(15));
        assert!(stopped.expect("the server is still running").success());
    }
}

/// Startup checks every log, so its memory must not depend on their size.
#[cfg(target_os = "linux")]
#[test]
fn a_large_log_is_not_read_into_memory_at_startup() {
    let dir = tempfile::tempdir().unwrap();
    drop(Server::start(dir.path()));
    let log = std::fs::File::create(dir.path().join("db/999999.log")).unwrap();
    log.set_len(64 << 20).unwrap();
    let server = Server::start(dir.path());
    let peak = peak_mib(&server);
    assert!(peak < 64, "{peak} MiB");
}

#[cfg(target_os = "linux")]
fn peak_mib(server: &Server) -> u64 {
    let status = std::fs::read_to_string(format!("/proc/{}/status", server.id())).unwrap();
    let peak = status.lines().find_map(|line| line.strip_prefix("VmHWM:")).unwrap();
    peak.trim().trim_end_matches(" kB").parse::<u64>().unwrap() / 1024
}

/// Decoded, a tiny object takes about 100 times its size as text.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn bodies_full_of_tiny_objects_do_not_exhaust_memory() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let send = |key: String, data: String| {
        let mut sent = body(&key, "");
        sent["content"] = json!({ "kind": "json", "data": "DATA" });
        let raw = sent.to_string().replace("\"DATA\"", &data);
        let request = Client::new().post(format!("{}/v1/experience", server.base));
        request.bearer_auth(TOKEN).header("Content-Type", "application/json").body(raw).send()
    };
    let objects = |count: usize| format!("[{}]", vec!["{\"\":0}"; count].join(","));
    let mut requests = JoinSet::new();
    for index in 0..16 {
        requests.spawn(send(format!("many{index}"), objects(145_000)));
    }
    for response in requests.join_all().await {
        assert_error(response.unwrap(), 400, "INVALID_REQUEST").await;
    }
    // The body, its content, context and labels, and the outer array count too.
    let accepted = send("most".into(), objects(10_000 - 5)).await.unwrap();
    event_id(accepted).await;
    assert_error(send("over".into(), objects(10_000 - 4)).await.unwrap(), 400, "INVALID_REQUEST")
        .await;
    let peak = peak_mib(&server);
    assert!(peak < 192, "{peak} MiB");
}

/// `1e15` is stored as `1000000000000000.0`, and unread replies are counted.
#[tokio::test]
async fn numbers_that_grow_when_stored_still_fit_a_reply() {
    let dir = tempfile::tempdir().unwrap();
    let base = serve(store_with_access(dir.path())).await;
    let sent = body("k", "").to_string();
    let numbers = vec!["1e15"; 200_000].join(",");
    let data = format!(r#"{{"kind":"json","data":[{numbers}]}}"#);
    let sent = sent.replace(r#"{"kind":"text","text":""}"#, &data);
    let post = Client::new().post(format!("{base}/v1/experience")).bearer_auth(TOKEN);
    let response = post.header("Content-Type", "application/json").body(sent).send();
    let id = event_id(response.await.unwrap()).await;
    let found = lookup(&base, TOKEN, &id).await;
    assert_eq!(found.status(), 200);
    assert!(found.bytes().await.unwrap().len() > 3_700_000);
}

#[test]
fn the_health_command_checks_the_address_that_the_server_was_given() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let port = server.base.rsplit_once(':').unwrap().1.to_owned();
    let healthy = |address: String| {
        let mut health = std::process::Command::new(env!("CARGO_BIN_EXE_anvaydb"));
        health.arg("health").env("ANVAY_LISTEN", address).stderr(std::process::Stdio::null());
        health.status().unwrap().success()
    };
    assert!(healthy(format!("0.0.0.0:{port}")));
    assert!(healthy(format!("127.0.0.1:{port}")));
    drop(server);
    assert!(!healthy(format!("127.0.0.1:{port}")));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn many_lookups_of_a_large_event_do_not_exhaust_memory() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let mut sent = body("numbers", "");
    sent["content"] = json!({ "kind": "json", "data": vec![0; 520_000] });
    let id = event_id(capture(&server.base, TOKEN, &sent).await).await;
    let mut requests = JoinSet::new();
    for _ in 0..64 {
        let (base, id) = (server.base.clone(), id.clone());
        requests.spawn(async move { lookup(&base, TOKEN, &id).await.status() });
    }
    let answers = requests.join_all().await;
    assert!(answers.iter().any(|status| *status == 200));
    // One that waits too long for its turn, on a slow machine, is told to come back.
    assert!(answers.iter().all(|status| matches!(status.as_u16(), 200 | 503)), "{answers:?}");
    // Decoded all at once, they would take a gigabyte. This is a debug build, which
    // needs about 60 MiB more than a release build.
    let peak = peak_mib(&server);
    assert!(peak < 384, "{peak} MiB");
}

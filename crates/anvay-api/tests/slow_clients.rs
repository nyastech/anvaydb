//! Clients that read slowly, or not at all, must not use up the server.
#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing, clippy::panic)]

mod support;

use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anvay_api::{Config, Limits, Models};
use anvay_core::{Action, Grant, Principal, ScopePath};
use anvay_storage::{Options, Store};
use anvay_worker::Fingerprinter;
use reqwest::Client;
use serde_json::{Value, json};
use support::{
    ACTOR, Running, SCOPE, Server, TOKEN, assert_error, body, capture, event_id, lookup,
};
use tokio::net::TcpListener;
use uuid::Uuid;

const OTHER_TOKEN: &str = "other-token";

/// A server inside the test, with two callers in tenants of their own.
async fn serve(dir: &std::path::Path, limits: Limits) -> (String, Running) {
    let store = Arc::new(Store::open(dir, Options::default()).unwrap());
    let actor = Principal::parse(ACTOR).unwrap();
    let grants = [Action::Capture, Action::Lookup, Action::Recall].map(|action| Grant {
        principal: actor.clone(),
        scope: ScopePath::parse(SCOPE).unwrap(),
        action,
        expires_at: None,
        revoked: false,
    });
    for token in [TOKEN, OTHER_TOKEN] {
        store.provision(Uuid::now_v7(), &actor, token, &grants).unwrap();
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let jobs = anvay_worker::Options::default();
    let config = Config {
        processor: Fingerprinter,
        jobs,
        limits,
        models: Models::default(),
        tls: None,
        backups: None,
        access: None,
    };
    (base, Running::start(store, config, listener, None))
}

/// Asks for an event `times` times over one connection and reads nothing.
fn ask_and_stop_reading(base: &str, id: &str, times: usize) -> TcpStream {
    let address = base.trim_start_matches("http://");
    let mut stream = TcpStream::connect(address).unwrap();
    let request = format!(
        "GET /v1/events/{id} HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {TOKEN}\r\n\r\n"
    );
    stream.write_all(request.repeat(times).as_bytes()).unwrap();
    stream
}

/// Reads all that arrives until the server closes the connection.
fn read_to_end(mut stream: TcpStream) -> usize {
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut buffer = vec![0; 1 << 20];
    let mut total = 0;
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => return total,
            Ok(count) => total += count,
            Err(error) if error.kind() == ErrorKind::ConnectionReset => return total,
            Err(error) => panic!("the server did not close the connection: {error}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn v09a_11_unread_replies_hold_limited_memory_and_leave_room_for_others() {
    let dir = tempfile::tempdir().unwrap();
    let limits = Limits {
        reply: Duration::from_secs(8),
        // Room for one caller's lookup being built and one unread reply, not two.
        reply_bytes: 12 << 20,
        caller_reply_bytes: 11 << 19,
        ..Limits::default()
    };
    let (base, running) = serve(dir.path(), limits).await;
    let large = body("k", &"a".repeat(1_000_000));
    let id = event_id(capture(&base, TOKEN, &large).await).await;
    let other = event_id(capture(&base, OTHER_TOKEN, &large).await).await;
    let started = Instant::now();
    // Several replies each, since the operating system buffers the first few.
    let stalled: Vec<_> = (0..2).map(|_| ask_and_stop_reading(&base, &id, 20)).collect();
    tokio::time::sleep(Duration::from_secs(1)).await;
    // The first caller has used its share, and the other one is still served.
    assert_error(lookup(&base, TOKEN, &id).await, 503, "SERVER_BUSY").await;
    let reply = lookup(&base, OTHER_TOKEN, &other).await;
    assert_eq!(reply.bytes().await.unwrap().len() / 1_000_000, 1);
    // Small replies need no such memory.
    assert_eq!(capture(&base, TOKEN, &body("small", "a")).await.status(), 202);
    // Stalled connections are closed in time, and their memory is free again.
    tokio::time::sleep(Duration::from_secs(10).saturating_sub(started.elapsed())).await;
    assert_eq!(lookup(&base, TOKEN, &id).await.status(), 200);
    for stream in stalled {
        assert!(read_to_end(stream) < 20_000_000);
    }
    running.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn v09a_11_a_client_that_reads_a_little_at_a_time_gains_no_time() {
    let dir = tempfile::tempdir().unwrap();
    let limits = Limits { reply: Duration::from_secs(1), ..Limits::default() };
    let (base, running) = serve(dir.path(), limits).await;
    let id = event_id(capture(&base, TOKEN, &body("k", &"a".repeat(1_000_000))).await).await;
    // More than the operating system buffers, so the server has to wait.
    let mut stream = ask_and_stop_reading(&base, &id, 20);
    let started = Instant::now();
    let mut total = 0;
    while started.elapsed() < Duration::from_secs(3) {
        total += stream.read(&mut [0; 1024]).unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    total += read_to_end(stream);
    assert!((1_000_000..19_000_000).contains(&total), "{total} bytes");
    running.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn v09a_11_idle_and_unfinished_connections_give_up_their_places() {
    let dir = tempfile::tempdir().unwrap();
    let limits = Limits {
        connections: 8,
        idle: Duration::from_secs(1),
        request: Duration::from_secs(2),
        ..Limits::default()
    };
    let (base, running) = serve(dir.path(), limits).await;
    let address = base.trim_start_matches("http://");
    let connect = |sent: &[u8]| {
        let mut stream = TcpStream::connect(address).unwrap();
        stream.write_all(sent).unwrap();
        stream
    };
    let started = Instant::now();
    let idle: Vec<_> = (0..4).map(|_| connect(b"")).collect();
    let unfinished: Vec<_> = (0..4).map(|_| connect(b"GET /v1/admin/ready HTTP/1.1\r\n")).collect();
    tokio::time::sleep(Duration::from_millis(100)).await;
    // All places are taken, so this one waits for a connection to be closed.
    let ready = Client::new().get(format!("{base}/v1/admin/ready")).send().await.unwrap();
    assert_eq!(ready.status(), 200);
    let waited = started.elapsed();
    assert!((Duration::from_millis(900)..Duration::from_secs(3)).contains(&waited), "{waited:?}");
    for stream in idle.into_iter().chain(unfinished) {
        assert_eq!(read_to_end(stream), 0);
    }
    assert!(started.elapsed() < Duration::from_secs(5));
    running.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn v09a_11_many_slow_readers_do_not_exhaust_memory() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let id = event_id(capture(&server.base, TOKEN, &body("k", &"a".repeat(1_000_000))).await).await;
    let stalled: Vec<_> = (0..200).map(|_| ask_and_stop_reading(&server.base, &id, 10)).collect();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(capture(&server.base, TOKEN, &body("small", "a")).await.status(), 202);
    let status = std::fs::read_to_string(format!("/proc/{}/status", server.id())).unwrap();
    let peak = status.lines().find_map(|line| line.strip_prefix("VmHWM:")).unwrap();
    let peak: u64 = peak.trim().trim_end_matches(" kB").parse::<u64>().unwrap() / 1024;
    // Unlimited, the replies alone would take 200 MiB.
    assert!(peak < 256, "{peak} MiB");
    drop(stalled);
}

#[tokio::test(flavor = "multi_thread")]
async fn v09a_10_an_abandoned_recall_frees_its_place_and_captures_go_on() {
    let dir = tempfile::tempdir().unwrap();
    let (base, running) = serve(dir.path(), Limits::default()).await;
    // Large enough that reading them takes longer than the callers wait.
    let data: Vec<Value> = (0..9_000).map(|n| json!({ "alpha": n })).collect();
    for n in 0..20 {
        let mut sent = body(&format!("k{n}"), "");
        sent["content"] = json!({ "kind": "json", "data": data });
        event_id(capture(&base, TOKEN, &sent).await).await;
    }
    let ask = || {
        let sent = json!({ "scope": SCOPE, "query": "alpha" });
        Client::new().post(format!("{base}/v1/recall")).bearer_auth(TOKEN).json(&sent)
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let found: Value = ask().send().await.unwrap().json().await.unwrap();
        if found["layers"]["events"].as_array().is_some_and(|events| events.len() == 10) {
            break;
        }
        assert!(Instant::now() < deadline, "{found}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // More than there are places, and none of them waits for its answer.
    let mut abandoned = 0;
    for _ in 0..40 {
        let result = ask().timeout(Duration::from_millis(3)).send().await;
        abandoned += usize::from(result.is_err_and(|error| error.is_timeout()));
    }
    assert!(abandoned > 20, "{abandoned}");
    let captured = Client::new().post(format!("{base}/v1/experience")).bearer_auth(TOKEN);
    let captured = captured.timeout(Duration::from_secs(2)).json(&body("after", "beta")).send();
    assert_eq!(captured.await.unwrap().status(), 202);
    assert_eq!(ask().timeout(Duration::from_secs(5)).send().await.unwrap().status(), 200);
    running.stop().await;
}

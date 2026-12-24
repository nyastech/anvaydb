#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod support;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anvay_core::{Action, Grant, Principal, ScopePath};
use anvay_storage::{FaultPoint, Options, Store, StoreError};
use reqwest::{Client, Response};
use serde_json::{Value, json};
use support::{
    ACTOR, SCOPE, Server, TOKEN, assert_stored, body, capture, command, event_id, lookup,
};
use tokio::net::TcpListener;
use tokio::task::JoinSet;

const OTHER_TOKEN: &str = "ffffffffffffffffffffffffffffffff";

async fn assert_error(response: Response, status: u16, code: &str) -> Value {
    assert_eq!(response.status(), status);
    let challenge = response.headers().get("WWW-Authenticate").map(|value| value.to_str().unwrap());
    assert_eq!(challenge, (status == 401).then_some("Bearer"));
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error_code"], code);
    body
}

async fn serve(store: Store) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = anvay_api::router(Arc::new(store));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

#[tokio::test]
async fn v03a_06_12_capture_survives_a_kill_and_replays() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let first = event_id(capture(&server.base, TOKEN, &body("k", "a")).await).await;
    let before: Value = lookup(&server.base, TOKEN, &first).await.json().await.unwrap();
    assert_eq!(before["id"], first.as_str());
    assert_eq!(before["content"], json!({ "kind": "text", "text": "a" }));
    assert_eq!(before["context"]["observed_at"], "2026-12-23T06:00:00Z");
    drop(server);

    let server = Server::start(dir.path());
    assert_eq!(event_id(capture(&server.base, TOKEN, &body("k", "a")).await).await, first);
    let after: Value = lookup(&server.base, TOKEN, &first).await.json().await.unwrap();
    assert_eq!(before, after);
}

#[tokio::test]
async fn v03a_03_concurrent_http_retries_return_one_id() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let mut clients = JoinSet::new();
    for _ in 0..32 {
        let base = server.base.clone();
        clients.spawn(async move { event_id(capture(&base, TOKEN, &body("k", "a")).await).await });
    }
    let ids = clients.join_all().await;
    assert!(ids.iter().all(|id| *id == ids[0]));
}

#[tokio::test]
async fn v03a_01_04_08_client_contract_for_json_conflicts_and_bad_input() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let mut structured = body("json", "");
    structured["content"] = json!({ "kind": "json", "data": { "verdict": "rejected" } });
    let id = event_id(capture(&server.base, TOKEN, &structured).await).await;
    let stored: Value = lookup(&server.base, TOKEN, &id).await.json().await.unwrap();
    assert_eq!(stored["content"], structured["content"]);

    let id = event_id(capture(&server.base, TOKEN, &body("k", "a")).await).await;
    let conflict = capture(&server.base, TOKEN, &body("k", "b")).await;
    let conflict = assert_error(conflict, 409, "PAYLOAD_MISMATCH").await;
    assert_eq!(conflict["details"]["existing_event_id"], id.as_str());

    let edits: [(&str, Value); 7] = [
        ("/content/text", json!("  ")),
        ("/context/observed_at", json!("yesterday")),
        ("/modality", json!("telepathy")),
        ("/scope", json!("org")),
        ("/modality", json!({ "feedback": null })),
        ("/idempotency_key", Value::Null),
        ("/content", json!({ "kind": "text", "text": "a", "data": {} })),
    ];
    for (path, value) in edits {
        let mut bad = body("bad", "a");
        *bad.pointer_mut(path).unwrap() = value;
        assert_error(capture(&server.base, TOKEN, &bad).await, 400, "INVALID_REQUEST").await;
    }
    assert_stored(server, dir.path(), 2);
}

#[tokio::test]
async fn v03a_09_body_limit_is_exact() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let overhead = body("k", "").to_string().len();
    let fits = "a".repeat(anvay_api::MAX_BODY_BYTES - overhead);
    let over = capture(&server.base, TOKEN, &body("k", &format!("{fits}a"))).await;
    assert_error(over, 413, "PAYLOAD_TOO_LARGE").await;
    assert_stored(server, dir.path(), 0);
    let server = Server::start(dir.path());
    event_id(capture(&server.base, TOKEN, &body("k", &fits)).await).await;
    assert_stored(server, dir.path(), 1);
}

#[tokio::test]
async fn v02a_04_bad_credentials_and_forged_actors_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let response = capture(&server.base, OTHER_TOKEN, &body("k", "a")).await;
    assert_error(response, 401, "UNAUTHENTICATED").await;
    let url = format!("{}/v1/experience", server.base);
    let bare = Client::new().post(&url).json(&body("k", "a")).send().await.unwrap();
    assert_error(bare, 401, "UNAUTHENTICATED").await;
    for (actor, status, code) in
        [("agent:other", 403, "FORBIDDEN"), ("nonsense", 401, "UNAUTHENTICATED")]
    {
        let request = Client::new().post(&url).bearer_auth(TOKEN).header("X-Cortex-Actor", actor);
        let response = request.json(&body("k", "a")).send().await.unwrap();
        assert_error(response, status, code).await;
    }
}

#[tokio::test]
async fn v02a_04_repeated_identity_headers_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let url = format!("{}/v1/experience", server.base);
    let send = |headers: &[(&'static str, String)]| {
        let mut request = Client::new().post(&url).json(&body("k", "a"));
        for (name, value) in headers {
            request = request.header(*name, value);
        }
        request.send()
    };
    let token = ("Authorization", format!("Bearer {TOKEN}"));
    let actor = ("X-Cortex-Actor", ACTOR.to_owned());
    let forged = ("X-Cortex-Actor", "agent:other".to_owned());
    let other = ("Authorization", format!("Bearer {OTHER_TOKEN}"));
    for headers in [[token.clone(), actor.clone(), forged], [token.clone(), other, actor.clone()]] {
        assert_error(send(&headers).await.unwrap(), 401, "UNAUTHENTICATED").await;
    }
    event_id(send(&[token, actor]).await.unwrap()).await;
}

#[tokio::test]
async fn v02a_04_a_unicode_actor_header_must_match_exactly() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), Options::default()).unwrap();
    let tenant = store.create_tenant().unwrap();
    let actor = Principal::parse("user:José").unwrap();
    store.add_credential(tenant, &actor, TOKEN, None).unwrap();
    let url = format!("{}/v1/events/{}", serve(store).await, uuid::Uuid::nil());
    // With no grant, a verified actor is told only that nothing was found.
    let latin1: &[u8] = b"user:Jos\xe9";
    for (header, status) in [("user:José".as_bytes(), 404), (b"user:Jose", 403), (latin1, 401)] {
        let request = Client::new().get(&url).bearer_auth(TOKEN).header("X-Cortex-Actor", header);
        assert_eq!(request.send().await.unwrap().status(), status, "{header:?}");
    }
}

#[tokio::test]
async fn v02a_08_09_other_workspaces_are_denied_without_details() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), Options::default()).unwrap();
    let actor = Principal::parse(ACTOR).unwrap();
    for (token, scope) in [(TOKEN, SCOPE), (OTHER_TOKEN, "org:demo/ws:other")] {
        let tenant = store.create_tenant().unwrap();
        store.add_credential(tenant, &actor, token, None).unwrap();
        for action in [Action::Capture, Action::Lookup] {
            let scope = ScopePath::parse(scope).unwrap();
            let principal = actor.clone();
            let grant = Grant { principal, scope, action, expires_at: None, revoked: false };
            store.put_grant(tenant, &grant).unwrap();
        }
    }
    let base = serve(store).await;
    let id = event_id(capture(&base, TOKEN, &body("k", "secret")).await).await;

    let denied = capture(&base, OTHER_TOKEN, &body("k", "secret")).await;
    let denied = assert_error(denied, 403, "FORBIDDEN").await;
    assert_eq!(denied["details"], json!({}));
    let foreign = assert_error(lookup(&base, OTHER_TOKEN, &id).await, 404, "NOT_FOUND").await;
    let missing = lookup(&base, OTHER_TOKEN, "00000000-0000-0000-0000-000000000000").await;
    assert_eq!(foreign, assert_error(missing, 404, "NOT_FOUND").await);
    for text in [denied.to_string(), foreign.to_string()] {
        assert!(!text.contains("secret") && !text.contains(&id) && !text.contains("org:"));
    }
}

#[tokio::test]
async fn v01a_07_08_readiness_follows_the_durable_write_path() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let ready = reqwest::get(format!("{}/v1/admin/ready", server.base)).await.unwrap();
    assert_eq!(ready.status(), 200);
    assert_eq!(ready.json::<Value>().await.unwrap(), json!({ "status": "ready" }));
    drop(server);

    let hook = |point| match point {
        FaultPoint::BeforeCommit => Err(StoreError::Inconsistent("injected")),
        FaultPoint::AfterCommit => Ok(()),
    };
    let options = Options { fault: Some(Box::new(hook)) };
    let base = serve(Store::open(dir.path(), options).unwrap()).await;
    let response = capture(&base, TOKEN, &body("k", "a")).await;
    assert_error(response, 503, "STORAGE_UNAVAILABLE").await;
    let ready = reqwest::get(format!("{base}/v1/admin/ready")).await.unwrap();
    assert_eq!(ready.status(), 503);
}

#[test]
fn v01a_04_demo_without_a_token_fails_and_creates_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let status = command(&data).args(["--profile", "demo"]).status().unwrap();
    assert!(!status.success());
    for token in ["short", "0123456789abcdef 0123456789abcdef", "0123456789abcdef0123456789abcdé"]
    {
        let mut refused = command(&data);
        refused.args(["--profile", "demo"]).env("ANVAY_DEMO_TOKEN", token);
        assert!(!refused.status().unwrap().success(), "{token}");
    }
    assert!(!data.exists());
}

#[tokio::test]
async fn a_busy_address_leaves_the_store_and_its_access_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    drop(Server::start(dir.path()));
    let busy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = busy.local_addr().unwrap().to_string();
    let mut second = std::process::Command::new(env!("CARGO_BIN_EXE_anvaydb"));
    second.args(["serve", "--profile", "demo", "--listen", &address, "--data-dir"]);
    second.arg(dir.path()).env("ANVAY_DEMO_TOKEN", OTHER_TOKEN);
    assert!(!second.output().unwrap().status.success());
    let store = Store::open(dir.path(), Options::default()).unwrap();
    let base = serve(store).await;
    event_id(capture(&base, TOKEN, &body("k", "a")).await).await;
}

#[tokio::test]
async fn v01a_06_second_process_exits_while_the_first_keeps_running() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    assert!(!command(dir.path()).status().unwrap().success());
    let ready = reqwest::get(format!("{}/v1/admin/ready", server.base)).await.unwrap();
    assert_eq!(ready.status(), 200);
    event_id(capture(&server.base, TOKEN, &body("k", "a")).await).await;
}

#[tokio::test]
async fn demo_access_ends_when_the_demo_profile_is_not_active() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let id = event_id(capture(&server.base, TOKEN, &body("k", "a")).await).await;
    drop(server);
    let server = Server::spawn(command(dir.path()));
    let response = lookup(&server.base, TOKEN, &id).await;
    assert_error(response, 401, "UNAUTHENTICATED").await;
    drop(server);
    let server = Server::start(dir.path());
    assert_eq!(lookup(&server.base, TOKEN, &id).await.status(), 200);
}

#[tokio::test]
async fn accepted_json_reads_back_unchanged_and_rounded_numbers_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let url = format!("{}/v1/experience", server.base);
    let send = |data: String| {
        let mut sent = body("k", "");
        sent["content"] = json!({ "kind": "json", "data": "DATA" });
        let raw = sent.to_string().replace("\"DATA\"", &data);
        Client::new().post(&url).bearer_auth(TOKEN).body(raw).send()
    };
    for data in ["18446744073709551617".to_owned(), format!("{}{}", "[".repeat(65), "]".repeat(65))]
    {
        assert_error(send(data).await.unwrap(), 400, "INVALID_REQUEST").await;
    }
    let deepest = format!("{}18446744073709551615{}", "[".repeat(64), "]".repeat(64));
    let id = event_id(send(deepest.clone()).await.unwrap()).await;
    let stored: Value = lookup(&server.base, TOKEN, &id).await.json().await.unwrap();
    assert_eq!(stored["content"]["data"].to_string(), deepest);
}

#[tokio::test]
async fn positional_arrays_are_not_accepted_as_objects() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let good = body("k", "a");
    let whole = json!([SCOPE, "feedback", good["content"], good["context"], "k"]);
    let mut first = good.clone();
    first["context"] = json!(["2026-12-23T06:00:00Z", []]);
    let mut second = good;
    second["content"] = json!(["text", "a"]);
    for bad in [whole, first, second] {
        assert_error(capture(&server.base, TOKEN, &bad).await, 400, "INVALID_REQUEST").await;
    }
}

#[tokio::test]
async fn v01a_02_03_a_new_store_is_ready_and_keeps_its_identity() {
    let dir = tempfile::tempdir().unwrap();
    let mut formats = Vec::new();
    for _ in 0..2 {
        let server = Server::start(dir.path());
        let ready = reqwest::get(format!("{}/v1/admin/ready", server.base)).await.unwrap();
        assert_eq!(ready.status(), 200);
        let format = std::fs::read_to_string(dir.path().join("FORMAT")).unwrap();
        formats.push(serde_json::from_str::<Value>(&format).unwrap()["store_id"].clone());
    }
    assert!(formats[0].is_string());
    assert_eq!(formats[0], formats[1]);
}

#[tokio::test]
async fn the_bearer_scheme_ignores_case_but_the_token_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let url = format!("{}/v1/experience", server.base);
    for (header, status) in [
        (format!("bearer {TOKEN}"), 202),
        (format!("BEARER {TOKEN}"), 202),
        (format!("Bearer   {TOKEN}"), 202),
        (format!("Bearer {}", TOKEN.to_uppercase()), 401),
        (format!("Basic {TOKEN}"), 401),
    ] {
        let request = Client::new().post(&url).header("Authorization", &header);
        let response = request.json(&body("k", "a")).send().await.unwrap();
        assert_eq!(response.status(), status, "{header}");
    }
}

#[tokio::test]
async fn disconnected_readiness_clients_do_not_add_probes() {
    let dir = tempfile::tempdir().unwrap();
    drop(Store::open(dir.path(), Options::default()).unwrap());
    let probes = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&probes);
    let hook = move |point| {
        if point == FaultPoint::BeforeCommit {
            counter.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(300));
        }
        Ok(())
    };
    let options = Options { fault: Some(Box::new(hook)) };
    let base = serve(Store::open(dir.path(), options).unwrap()).await;
    let url = format!("{base}/v1/admin/ready");
    let impatient = Client::builder().timeout(Duration::from_millis(40)).build().unwrap();
    for _ in 0..5 {
        assert!(impatient.get(&url).send().await.is_err());
    }
    assert_eq!(reqwest::get(&url).await.unwrap().status(), 200);
    assert_eq!(probes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn v02a_08_09_other_workspaces_of_the_same_tenant_are_denied() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), Options::default()).unwrap();
    let tenant = store.create_tenant().unwrap();
    let other = "agent:other";
    for (token, actor, scope) in [(TOKEN, ACTOR, SCOPE), (OTHER_TOKEN, other, "org:demo/ws:other")]
    {
        let principal = Principal::parse(actor).unwrap();
        store.add_credential(tenant, &principal, token, None).unwrap();
        for action in [Action::Capture, Action::Lookup] {
            let (principal, scope) = (principal.clone(), ScopePath::parse(scope).unwrap());
            let grant = Grant { principal, scope, action, expires_at: None, revoked: false };
            store.put_grant(tenant, &grant).unwrap();
        }
    }
    let base = serve(store).await;
    let id = event_id(capture(&base, TOKEN, &body("k", "secret")).await).await;
    // No actor header, so only the credential decides.
    let get = |id: &str| {
        Client::new().get(format!("{base}/v1/events/{id}")).bearer_auth(OTHER_TOKEN).send()
    };
    let foreign = assert_error(get(&id).await.unwrap(), 404, "NOT_FOUND").await;
    let missing = get("00000000-0000-0000-0000-000000000000").await.unwrap();
    assert_eq!(foreign, assert_error(missing, 404, "NOT_FOUND").await);
    let url = format!("{base}/v1/experience");
    let write = Client::new().post(url).bearer_auth(OTHER_TOKEN).json(&body("k2", "x"));
    let denied = assert_error(write.send().await.unwrap(), 403, "FORBIDDEN").await;
    assert_eq!(denied["details"], json!({}));
}

#[tokio::test]
async fn stalled_uploads_hold_back_captures_only_until_they_time_out() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let address = server.base.trim_start_matches("http://");
    let head = format!(
        "POST /v1/experience HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {TOKEN}\r\n\
         Content-Length: 100\r\n\r\n"
    );
    // One per capture slot, each promising a body that never arrives.
    let mut stalled: Vec<_> = (0..16).map(|_| TcpStream::connect(address).unwrap()).collect();
    for stream in &mut stalled {
        stream.write_all(head.as_bytes()).unwrap();
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let payload = body("k", "a");
    let mut waiting = Box::pin(capture(&server.base, TOKEN, &payload));
    assert!(tokio::time::timeout(Duration::from_secs(1), &mut waiting).await.is_err());
    // Reads have their own limit, so they are not held back.
    assert_eq!(lookup(&server.base, TOKEN, "none").await.status(), 404);
    event_id(waiting.await).await;
    for mut stream in stalled {
        let mut status = [0; 12];
        stream.read_exact(&mut status).unwrap();
        assert_eq!(&status, b"HTTP/1.1 408");
    }
}

#[tokio::test]
async fn another_actors_key_conflicts_without_naming_its_event() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), Options::default()).unwrap();
    let tenant = store.create_tenant().unwrap();
    for (token, actor) in [(TOKEN, ACTOR), (OTHER_TOKEN, "agent:other")] {
        let principal = Principal::parse(actor).unwrap();
        store.add_credential(tenant, &principal, token, None).unwrap();
        let (scope, action) = (ScopePath::parse(SCOPE).unwrap(), Action::Capture);
        let grant = Grant { principal, scope, action, expires_at: None, revoked: false };
        store.put_grant(tenant, &grant).unwrap();
    }
    let base = serve(store).await;
    event_id(capture(&base, TOKEN, &body("k", "a")).await).await;
    let url = format!("{base}/v1/experience");
    let same = Client::new().post(url).bearer_auth(OTHER_TOKEN).json(&body("k", "a"));
    let conflict = assert_error(same.send().await.unwrap(), 409, "IDEMPOTENCY_KEY_TAKEN").await;
    assert_eq!(conflict["details"], json!({}));
}

/// The operating system refuses to grow any file past 4 MB, so a real log write
/// fails partway through.
#[tokio::test]
async fn v03a_11_a_real_write_failure_is_not_acknowledged_and_stops_writes() {
    let dir = tempfile::tempdir().unwrap();
    drop(Server::start(dir.path()));
    let mut limited = std::process::Command::new("bash");
    limited.args(["-c", "trap '' XFSZ; ulimit -f 4096; exec \"$@\"", "limited"]);
    let server = command(dir.path());
    limited.arg(server.get_program()).args(server.get_args()).args(["--profile", "demo"]);
    limited.env("ANVAY_DEMO_TOKEN", TOKEN).stdout(std::process::Stdio::piped());
    let server = Server::spawn(limited);
    let text = "x".repeat(900_000);
    let mut stored = Vec::new();
    for index in 0..10 {
        let response = capture(&server.base, TOKEN, &body(&format!("k{index}"), &text)).await;
        if response.status() != 202 {
            assert_error(response, 503, "STORAGE_UNAVAILABLE").await;
            break;
        }
        stored.push(event_id(response).await);
    }
    assert!((1..10).contains(&stored.len()), "{}", stored.len());
    // Even a small write that would fit is refused now.
    let small = capture(&server.base, TOKEN, &body("small", "a")).await;
    assert_error(small, 503, "STORAGE_UNAVAILABLE").await;
    assert_stored(server, dir.path(), stored.len());
    let server = Server::start(dir.path());
    for id in stored {
        assert_eq!(lookup(&server.base, TOKEN, &id).await.status(), 200);
    }
}

#[tokio::test]
async fn malformed_event_ids_get_the_same_json_error_as_missing_events() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let missing = lookup(&server.base, TOKEN, "00000000-0000-0000-0000-000000000000").await;
    let missing = assert_error(missing, 404, "NOT_FOUND").await;
    for malformed in ["none", "%FF", "%2F"] {
        let response = lookup(&server.base, TOKEN, malformed).await;
        assert_eq!(assert_error(response, 404, "NOT_FOUND").await, missing, "{malformed}");
    }
}

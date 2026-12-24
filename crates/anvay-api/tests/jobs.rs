#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod support;

use std::future::pending;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anvay_api::{Config, Limits};
use anvay_core::{Action, Fingerprint, Grant, JobError, JobPolicy, Principal, ScopePath};
use anvay_storage::{Event, Options, Store};
use anvay_worker::Processor;
use reqwest::{Client, Method, Response};
use serde_json::{Value, json};
use support::{
    ACTOR, SCOPE, Server, TOKEN, assert_error, assert_hidden, body, capture, command, event_id,
};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{Instant, sleep};
use uuid::Uuid;

const FIRST: Duration = Duration::from_millis(40);
const LONGEST: Duration = Duration::from_millis(200);
const POLICY: JobPolicy = JobPolicy {
    lease: Duration::from_secs(30),
    max_attempts: 6,
    first_delay: FIRST,
    max_delay: LONGEST,
};

/// Works, fails or hangs, as the test says.
#[derive(Default)]
struct Provider {
    down: AtomicBool,
    hangs: AtomicBool,
}

struct Remote(Arc<Provider>);

impl Processor for Remote {
    const VERSION: u32 = 1;

    async fn process(&self, event: Event) -> Result<Fingerprint, JobError> {
        if self.0.hangs.load(Ordering::Relaxed) {
            pending::<()>().await;
        }
        if self.0.down.load(Ordering::Relaxed) {
            return Err(JobError::Unavailable);
        }
        Ok(event.request.fingerprint().unwrap())
    }
}

/// The product's own serving code inside the test, with a processor the test
/// controls.
struct Local {
    base: String,
    metrics: String,
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

async fn serve(store: Arc<Store>, provider: &Arc<Provider>) -> Local {
    let index = Arc::new(support::index(&store));
    let listen = async || TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (public, metrics) = (listen().await, listen().await);
    let base = format!("http://{}", public.local_addr().unwrap());
    let metrics_url = format!("http://{}/metrics", metrics.local_addr().unwrap());
    let options = anvay_worker::Options {
        policy: POLICY,
        poll: Duration::from_millis(5),
        grace: Duration::from_millis(500),
        ..anvay_worker::Options::default()
    };
    let (stop, stopped) = oneshot::channel::<()>();
    let config = Config {
        processor: Remote(Arc::clone(provider)),
        jobs: options,
        limits: Limits::default(),
        embeddings: None,
    };
    let task = tokio::spawn(async move {
        let stopped = async { drop(stopped.await) };
        anvay_api::serve(store, index, config, public, Some(metrics), stopped).await.unwrap();
    });
    Local { base, metrics: metrics_url, stop, task }
}

/// A tenant whose actor may do `actions` in `SCOPE`.
fn tenant(store: &Store, token: &str, actions: &[Action]) -> Uuid {
    let actor = Principal::parse(ACTOR).unwrap();
    let grants: Vec<Grant> = actions
        .iter()
        .map(|action| Grant {
            principal: actor.clone(),
            scope: ScopePath::parse(SCOPE).unwrap(),
            action: *action,
            expires_at: None,
            revoked: false,
        })
        .collect();
    let tenant = Uuid::now_v7();
    store.provision(tenant, &actor, token, &grants).unwrap();
    tenant
}

fn open(dir: &Path) -> Arc<Store> {
    Arc::new(Store::open(dir, Options::default()).unwrap())
}

const ALL: [Action; 3] = [Action::Capture, Action::Lookup, Action::Operate];

async fn send(method: Method, base: &str, token: &str, path: &str) -> Response {
    Client::new().request(method, format!("{base}{path}")).bearer_auth(token).send().await.unwrap()
}

async fn get(base: &str, token: &str, path: &str) -> Response {
    send(Method::GET, base, token, path).await
}

async fn status(base: &str, id: &str) -> Value {
    let response = get(base, TOKEN, &format!("/v1/events/{id}/status")).await;
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

async fn replay(base: &str, token: &str, id: &str) -> Response {
    send(Method::POST, base, token, &format!("/v1/events/{id}/replay")).await
}

async fn failed_list(base: &str) -> Vec<Value> {
    let path = format!("/v1/jobs/failed?scope={SCOPE}");
    let response = get(base, TOKEN, &path).await;
    assert_eq!(response.status(), 200);
    let page: Value = response.json().await.unwrap();
    assert_eq!(page["next_after"], Value::Null);
    page["jobs"].as_array().unwrap().clone()
}

/// Polls until the status is `wanted`, and returns every different answer.
async fn wait_for(base: &str, id: &str, wanted: &str) -> Vec<Value> {
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut seen: Vec<Value> = Vec::new();
    loop {
        let now = status(base, id).await;
        let done = now["status"] == wanted;
        if seen.last() != Some(&now) {
            seen.push(now);
        }
        if done {
            return seen;
        }
        assert!(Instant::now() < deadline, "never {wanted}: {seen:?}");
        sleep(Duration::from_millis(2)).await;
    }
}

#[tokio::test]
async fn v04_01_a_captured_event_is_processed_and_stays_so() {
    let dir = tempfile::tempdir().unwrap();
    // While nothing runs jobs, the event waits.
    let store = open(dir.path());
    tenant(&store, TOKEN, &ALL);
    let base = support::serve(store).await;
    let sent = body("k", "Rejected.");
    let id = event_id(capture(&base, TOKEN, &sent).await).await;
    let waiting = json!({
        "event_id": id, "status": "captured", "attempts": 0, "last_error": null,
        "next_attempt_at": null,
    });
    assert_eq!(status(&base, &id).await, waiting);

    // The real executable processes its own event, and a restart changes nothing.
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let id = event_id(capture(&server.base, TOKEN, &sent).await).await;
    let done = wait_for(&server.base, &id, "indexed").await.pop().unwrap();
    assert_eq!((&done["attempts"], &done["last_error"]), (&json!(1), &Value::Null));
    drop(server);
    let server = Server::start(dir.path());
    sleep(Duration::from_millis(500)).await; // Two polls, had there been work.
    assert_eq!(status(&server.base, &id).await, done);
    drop(server);
    let store = open(dir.path());
    let caller = store.authenticate(TOKEN, anvay_worker::now()).unwrap();
    let event_id = Uuid::parse_str(&id).unwrap();
    let event = store.event(&caller, event_id, anvay_worker::now).unwrap().unwrap();
    let job = store.job_status(&caller, event_id, anvay_worker::now).unwrap().unwrap();
    let expected = event.request.fingerprint().unwrap();
    assert!(
        matches!(job.state, anvay_storage::JobState::Done { result, .. } if result == expected)
    );
    assert_eq!(store.record_counts(caller.tenant()).unwrap().jobs, 1);
}

#[tokio::test]
async fn v04_07_repeated_failures_back_off_and_then_stop() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    tenant(&store, TOKEN, &ALL);
    let provider = Arc::new(Provider::default());
    provider.down.store(true, Ordering::Relaxed);
    let server = serve(Arc::clone(&store), &provider).await;
    let started = Instant::now();
    let id = event_id(capture(&server.base, TOKEN, &body("k", "Rejected.")).await).await;
    let last = wait_for(&server.base, &id, "failed").await.pop().unwrap();
    let elapsed = started.elapsed();
    let failed = json!({
        "event_id": id, "status": "failed", "attempts": POLICY.max_attempts,
        "last_error": "unavailable", "next_attempt_at": null,
    });
    assert_eq!(last, failed);
    assert_eq!(failed_list(&server.base).await, [failed]);

    // Between them the attempts waited for exactly the delays of the policy,
    // which double, differ between events and stop growing at the limit.
    let event = Uuid::parse_str(&id).unwrap();
    let delays: Vec<Duration> =
        (1..POLICY.max_attempts).map(|attempt| POLICY.delay(event, attempt)).collect();
    for (attempt, delay) in (0..).zip(&delays) {
        let full = (FIRST * 2_u32.pow(attempt)).min(LONGEST);
        assert!(*delay > full / 2 && *delay <= full);
    }
    assert_ne!(delays[0], POLICY.delay(Uuid::from_u128(1), 1));
    let total: Duration = delays.iter().sum();
    assert!(elapsed >= total && elapsed < total + Duration::from_secs(5), "{elapsed:?} {total:?}");

    // It is not tried again.
    provider.down.store(false, Ordering::Relaxed);
    sleep(LONGEST * 2).await;
    assert_eq!(status(&server.base, &id).await["attempts"], POLICY.max_attempts);
}

#[tokio::test]
async fn v04_08_a_failed_job_is_replayed_once_and_no_other_is() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    tenant(&store, TOKEN, &ALL);
    let provider = Arc::new(Provider::default());
    provider.down.store(true, Ordering::Relaxed);
    let server = serve(Arc::clone(&store), &provider).await;
    let id = event_id(capture(&server.base, TOKEN, &body("k", "Rejected.")).await).await;
    wait_for(&server.base, &id, "failed").await;

    // Held after the replay, so that the other requests meet an unfinished job.
    provider.hangs.store(true, Ordering::Relaxed);
    provider.down.store(false, Ordering::Relaxed);
    let mut requests = JoinSet::new();
    for _ in 0..32 {
        let (base, id) = (server.base.clone(), id.clone());
        requests.spawn(async move { replay(&base, TOKEN, &id).await });
    }
    let (accepted, refused): (Vec<_>, Vec<_>) =
        requests.join_all().await.into_iter().partition(|response| response.status() == 202);
    assert_eq!((accepted.len(), refused.len()), (1, 31));
    for response in refused {
        assert_error(response, 409, "JOB_NOT_FAILED").await;
    }
    wait_for(&server.base, &id, "processing").await;
    let before = status(&server.base, &id).await;
    assert_error(replay(&server.base, TOKEN, &id).await, 409, "JOB_NOT_FAILED").await;
    assert_eq!(status(&server.base, &id).await, before);
    assert_eq!(failed_list(&server.base).await, [] as [Value; 0]);

    // Stopping releases the held job, and the next start finishes it.
    server.stop.send(()).unwrap();
    server.task.await.unwrap();
    provider.hangs.store(false, Ordering::Relaxed);
    let server = serve(Arc::clone(&store), &provider).await;
    let done = wait_for(&server.base, &id, "indexed").await.pop().unwrap();
    assert_error(replay(&server.base, TOKEN, &id).await, 409, "JOB_NOT_FAILED").await;
    assert_eq!(status(&server.base, &id).await, done);
}

/// Another actor of the same tenant and scope, with only one grant.
fn add_actor(store: &Store, tenant: Uuid, name: &str, token: &str, action: Action) {
    let principal = Principal::parse(name).unwrap();
    store.add_credential(tenant, &principal, token, None).unwrap();
    let scope = ScopePath::parse(SCOPE).unwrap();
    let grant = Grant { principal, scope, action, expires_at: None, revoked: false };
    store.put_grant(tenant, &grant).unwrap();
}

#[tokio::test]
async fn v04_09_status_and_replay_need_the_exact_grant() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let [stranger, reader, writer, operator] = ["s", "r", "w", "o"].map(|name| name.repeat(32));
    let owner = tenant(&store, TOKEN, &ALL);
    tenant(&store, &stranger, &ALL);
    add_actor(&store, owner, "agent:reader", &reader, Action::Lookup);
    add_actor(&store, owner, "agent:writer", &writer, Action::Capture);
    add_actor(&store, owner, "agent:operator", &operator, Action::Operate);
    let provider = Arc::new(Provider::default());
    provider.down.store(true, Ordering::Relaxed);
    let server = serve(Arc::clone(&store), &provider).await;
    let base = &server.base;
    let id = event_id(capture(base, TOKEN, &body("k", "Rejected.")).await).await;
    let failed = wait_for(base, &id, "failed").await.pop().unwrap();

    let status_path = format!("/v1/events/{id}/status");
    let list_path = format!("/v1/jobs/failed?scope={SCOPE}");
    let mut errors = Vec::new();
    for token in [&stranger, &writer, &operator] {
        errors.push(assert_error(get(base, token, &status_path).await, 404, "NOT_FOUND").await);
    }
    for token in [&stranger, &reader, &writer] {
        errors.push(assert_error(replay(base, token, &id).await, 404, "NOT_FOUND").await);
    }
    let unknown = replay(base, TOKEN, &Uuid::now_v7().to_string()).await;
    errors.push(assert_error(unknown, 404, "NOT_FOUND").await);
    assert!(errors.windows(2).all(|pair| pair[0] == pair[1]), "{errors:?}");
    for token in [&reader, &writer] {
        errors.push(assert_error(get(base, token, &list_path).await, 403, "FORBIDDEN").await);
    }
    let elsewhere = get(base, TOKEN, "/v1/jobs/failed?scope=org:demo").await;
    errors.push(assert_error(elsewhere, 403, "FORBIDDEN").await);
    assert_hidden(&errors, &[id.clone(), SCOPE.into(), ACTOR.into()]);
    // The other tenant may operate a scope of the same name, and sees only its own.
    let own: Value = get(base, &stranger, &list_path).await.json().await.unwrap();
    assert_eq!(own, json!({ "jobs": [], "next_after": null }));
    for path in [&status_path, &list_path] {
        let response = get(base, "unknown", path).await;
        assert_error(response, 401, "UNAUTHENTICATED").await;
    }
    assert_eq!(status(base, &id).await, failed);
    assert_eq!(failed_list(base).await, std::slice::from_ref(&failed));
}

#[tokio::test]
async fn v04_13_stopping_releases_a_running_job_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    tenant(&store, TOKEN, &ALL);
    let provider = Arc::new(Provider::default());
    provider.hangs.store(true, Ordering::Relaxed);
    let server = serve(Arc::clone(&store), &provider).await;
    let id = event_id(capture(&server.base, TOKEN, &body("k", "Rejected.")).await).await;
    let running = wait_for(&server.base, &id, "processing").await.pop().unwrap();
    assert_eq!(running["attempts"], 1);
    let asked = Instant::now();
    server.stop.send(()).unwrap();
    server.task.await.unwrap();
    // Far less than the 10 seconds a stop may take, or the 30 of a lease.
    assert!(asked.elapsed() < Duration::from_secs(5), "{:?}", asked.elapsed());
    drop(store);
    provider.hangs.store(false, Ordering::Relaxed);
    let server = serve(open(dir.path()), &provider).await;
    let done = wait_for(&server.base, &id, "indexed").await.pop().unwrap();
    assert_eq!(done["attempts"], 1, "the stopped attempt was given back");
}

async fn metric(server: &Local, name: &str) -> f64 {
    let text = reqwest::get(&server.metrics).await.unwrap().text().await.unwrap();
    let line = text.lines().find_map(|line| line.strip_prefix(&format!("{name} ")));
    line.expect(name).parse().unwrap()
}

#[tokio::test]
async fn v04_16_metrics_count_the_work_and_reveal_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path());
    let id_of_tenant = tenant(&store, TOKEN, &ALL);
    let provider = Arc::new(Provider::default());
    provider.down.store(true, Ordering::Relaxed);
    let server = serve(Arc::clone(&store), &provider).await;
    let id = event_id(capture(&server.base, TOKEN, &body("k", "Rejected.")).await).await;
    wait_for(&server.base, &id, "failed").await;
    let attempts = f64::from(POLICY.max_attempts);
    for (name, value) in [
        ("anvay_jobs{state=\"failed\"}", 1.0),
        ("anvay_job_attempts_total", attempts),
        ("anvay_job_retries_total", attempts - 1.0),
        ("anvay_jobs_failed_total", 1.0),
        ("anvay_jobs_completed_total", 0.0),
        ("anvay_oldest_job_age_seconds", 0.0),
        ("anvay_store_writable", 1.0),
    ] {
        assert!((metric(&server, name).await - value).abs() < 1e-9, "{name}");
    }
    provider.hangs.store(true, Ordering::Relaxed);
    let second = event_id(capture(&server.base, TOKEN, &body("k2", "Rejected.")).await).await;
    wait_for(&server.base, &second, "processing").await;
    sleep(Duration::from_millis(50)).await;
    assert!((metric(&server, "anvay_jobs{state=\"leased\"}").await - 1.0).abs() < 1e-9);
    let age = metric(&server, "anvay_oldest_job_age_seconds").await;
    assert!((0.05..15.0).contains(&age), "{age}");

    let text = reqwest::get(&server.metrics).await.unwrap().text().await.unwrap();
    for private in [&id, &second, SCOPE, ACTOR, "Rejected", &id_of_tenant.to_string()] {
        assert!(!text.contains(private), "{private}");
    }
    assert_eq!(get(&server.base, TOKEN, "/metrics").await.status(), 404);
}

/// Metrics need no login, so the executable serves them only when asked to.
#[tokio::test]
async fn the_executable_serves_metrics_only_on_their_own_address() {
    let dir = tempfile::tempdir().unwrap();
    let free = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap();
    let mut command = command(dir.path());
    command.arg("--metrics-listen").arg(free.to_string());
    let server = Server::spawn(command);
    let text = reqwest::get(format!("http://{free}/metrics")).await.unwrap().text().await.unwrap();
    assert!(text.contains("anvay_store_writable 1"));
    assert_eq!(reqwest::get(format!("{}/metrics", server.base)).await.unwrap().status(), 404);
}

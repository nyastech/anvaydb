#![allow(dead_code)] // Each test file uses its own part of these helpers.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anvay_api::{Config, Limits, Models};
use anvay_core::{Action, Grant, Principal, ScopePath, Timestamp};
use anvay_index::TextIndex;
use anvay_storage::{Options, Store};
use anvay_worker::Processor;
use reqwest::{Client, RequestBuilder, Response};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use uuid::Uuid;

pub const TOKEN: &str = "0123456789abcdef0123456789abcdef";
pub const PERSON_TOKEN: &str = "fedcba9876543210fedcba9876543210";
pub const POLICIES: &str = "org:demo";
pub const ACTOR: &str = "agent:prospector";
pub const SCOPE: &str = "org:demo/dept:sales/agent:prospector";

pub fn command(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_anvaydb"));
    command.args(["serve", "--listen", "127.0.0.1:0", "--data-dir"]).arg(dir);
    command.env_remove("ANVAY_DEMO_TOKEN").stdout(Stdio::piped()).stderr(Stdio::null());
    command
}

/// A real server process. Dropping it sends SIGKILL.
pub struct Server {
    child: Child,
    pub base: String,
}

impl Server {
    pub fn start(dir: &Path) -> Self {
        let mut command = command(dir);
        command.args(["--profile", "demo"]).env("ANVAY_DEMO_TOKEN", TOKEN);
        Self::spawn(command)
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Asks the server to stop and returns its exit status, or `None` if it is
    /// still running after `limit`.
    pub fn terminate(mut self, limit: Duration) -> Option<ExitStatus> {
        let pid = self.child.id().to_string();
        assert!(Command::new("kill").args(["-TERM", &pid]).status().unwrap().success());
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().unwrap() {
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    pub fn spawn(mut command: Command) -> Self {
        let mut child = command.spawn().unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
        let base = line.trim().strip_prefix("listening on ").expect("server started").to_owned();
        Self { child, base }
    }
}

/// Kills the server, reopens its store and requires exactly this many captured
/// events, each with one receipt, one job and one index change.
pub fn assert_stored(server: Server, dir: &Path, expected: usize) {
    drop(server);
    let store = Store::open(dir, Options::default()).unwrap();
    let identity = store.authenticate(TOKEN, Timestamp::from_micros(0)).unwrap();
    let counts = store.record_counts(identity.tenant()).unwrap();
    let all = [counts.events, counts.receipts, counts.jobs, counts.changes];
    assert_eq!(all, [expected; 4]);
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Access for an agent and for Lena, who may promote what the agent has learned. The demo
/// has only the agent.
pub fn provision_person(dir: &Path) {
    let store = Store::open(dir, Options::default()).unwrap();
    let (tenant, lena) = (Uuid::now_v7(), "user:lena");
    let agent = Principal::parse(ACTOR).unwrap();
    store.provision(tenant, &agent, TOKEN, &[]).unwrap();
    store.add_credential(tenant, &Principal::parse(lena).unwrap(), PERSON_TOKEN, None).unwrap();
    let put = |principal, scope, actions: &[Action]| {
        for action in actions {
            let grant = Grant {
                principal: Principal::parse(principal).unwrap(),
                scope: ScopePath::parse(scope).unwrap(),
                action: *action,
                expires_at: None,
                revoked: false,
            };
            store.put_grant(tenant, &grant).unwrap();
        }
    };
    let (knows, decides) =
        ([Action::Capture, Action::Lookup, Action::Recall], [Action::Assert, Action::Decide]);
    put(ACTOR, SCOPE, &knows);
    put(ACTOR, SCOPE, &decides);
    put(ACTOR, SCOPE, &[Action::Operate, Action::Erase]);
    put(lena, SCOPE, &[Action::Recall]);
    put(lena, POLICIES, &[Action::Promote, Action::Recall, Action::Lookup]);
}

pub fn server_with_person(dir: &Path) -> Server {
    provision_person(dir);
    Server::spawn(command(dir))
}

pub fn body(key: &str, text: &str) -> Value {
    json!({
        "scope": SCOPE,
        "modality": "feedback",
        "content": { "kind": "text", "text": text },
        "context": { "observed_at": "2026-12-23T06:00:00Z", "labels": ["review"] },
        "idempotency_key": key,
    })
}

fn signed(request: RequestBuilder, token: &str) -> RequestBuilder {
    request.bearer_auth(token).header("X-Cortex-Actor", ACTOR)
}

pub async fn capture(base: &str, token: &str, body: &Value) -> Response {
    let request = Client::new().post(format!("{base}/v1/experience?wait=captured"));
    signed(request, token).json(body).send().await.unwrap()
}

pub async fn lookup(base: &str, token: &str, event_id: &str) -> Response {
    let request = Client::new().get(format!("{base}/v1/events/{event_id}"));
    signed(request, token).send().await.unwrap()
}

/// Waits for the first index, which is built after the start. Until then a recall is refused.
pub async fn searchable(base: &str) {
    let ask = json!({ "scope": SCOPE, "query": "anything" });
    let request = reqwest::Client::new().post(format!("{base}/v1/recall")).bearer_auth(TOKEN);
    let request = request.json(&ask);
    for _ in 0..500 {
        let reply = request.try_clone().unwrap().send().await.unwrap();
        if reply.status() == 200 {
            return;
        }
        assert_error(reply, 503, "INDEX_REBUILDING").await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    unreachable!("the index was never built")
}

pub async fn event_id(response: Response) -> String {
    assert_eq!(response.status(), 202);
    let body: Value = response.json().await.unwrap();
    body["event_id"].as_str().unwrap().to_owned()
}

pub async fn assert_error(response: Response, status: u16, code: &str) -> Value {
    assert_eq!(response.status(), status);
    let challenge = response.headers().get("WWW-Authenticate").map(|value| value.to_str().unwrap());
    assert_eq!(challenge, (status == 401).then_some("Bearer"));
    assert_eq!(response.headers()["Cache-Control"], "no-store");
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error_code"], code);
    body
}

/// Requires errors without details that mention nothing in `private`.
pub fn assert_hidden(errors: &[Value], private: &[String]) {
    for error in errors {
        assert_eq!(error["details"], json!({}));
        let text = error.to_string();
        assert!(!private.iter().any(|secret| text.contains(secret)), "{text}");
    }
}

pub fn index(store: &Arc<Store>) -> TextIndex {
    TextIndex::open(Arc::clone(store), store.data_dir())
}

/// The product's own serving code inside the test. A test must stop it before it
/// ends: a thread that still uses the store while the process exits crashes.
pub struct Running {
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl Running {
    pub fn start<P: Processor>(
        store: Arc<Store>, config: Config<P>, listener: TcpListener, metrics: Option<TcpListener>,
    ) -> Self {
        let index = Arc::new(index(&store));
        let (stop, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let stopped = async { drop(stopped.await) };
            anvay_api::serve(store, index, config, listener, metrics, stopped).await.unwrap();
        });
        Self { stop, task }
    }

    pub async fn stop(self) {
        self.stop.send(()).unwrap();
        self.task.await.unwrap();
    }
}

pub async fn serve(store: impl Into<Arc<Store>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let store = store.into();
    let index = Arc::new(index(&store));
    let app = anvay_api::router(store, index, Models::default(), Limits::default());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

/// Nothing is written for a store in memory, as in the other policy tests.
pub fn write_metrics(dir: &Path, name: &str, report: &Value) {
    let kind = Command::new("stat").args(["-f", "-c", "%T"]).arg(dir).output().unwrap();
    if kind.status.success() && ![&b"tmpfs"[..], b"ramfs"].contains(&kind.stdout.trim_ascii()) {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        std::fs::write(path, report.to_string()).unwrap();
    }
}

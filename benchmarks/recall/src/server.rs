//! A real server process, and requests that arrive at a fixed rate.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use reqwest::{Client, Response};
use serde_json::{Value, json};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, sleep_until};
use uuid::Uuid;

use crate::data::{scope, tenant, token};
use crate::{Result, provider};

/// Far above any acceptable time. A server that hangs must fail the run.
pub const HANG_TIMEOUT: Duration = Duration::from_secs(60);
pub const CLIENTS: usize = 16;

pub struct Server {
    child: Child,
    base: String,
    http: Client,
}

/// What one scope returned.
pub struct Answer {
    pub events: Vec<Value>,
    pub semantic: String,
}

/// `None` for any answer but a complete one.
fn answer(mut reply: Value) -> Option<Answer> {
    let events = reply.pointer_mut("/layers/events").map(Value::take)?;
    let semantic = reply.get("semantic")?.as_str()?.to_owned();
    Some(Answer { events: serde_json::from_value(events).ok()?, semantic })
}

impl Server {
    pub fn start(program: &Path, dir: &Path) -> Result<Self> {
        Self::start_with(program, dir, None)
    }

    /// Also searches by meaning, if it is given the address of a provider.
    pub fn start_with(program: &Path, dir: &Path, provider: Option<&str>) -> Result<Self> {
        let options = provider.map_or_else(Vec::new, |url| {
            let space = provider::space();
            let dimension = space.dimension.to_string();
            let options = [
                ("--embedding-url", url),
                ("--embedding-model", &space.model),
                ("--embedding-dimension", &dimension),
            ];
            options.map(|(name, value)| [name.to_owned(), value.to_owned()]).concat()
        });
        Self::start_with_options(program, dir, &options)
    }

    pub fn start_with_options(program: &Path, dir: &Path, options: &[String]) -> Result<Self> {
        let mut command = Command::new(program);
        command.args(["serve", "--listen", "127.0.0.1:0", "--data-dir"]).arg(dir).args(options);
        let child = command.stdout(Stdio::piped()).spawn()?;
        let http = Client::builder().timeout(HANG_TIMEOUT).build()?;
        // Owned from here on, so any failure below also stops the process.
        let mut server = Self { child, base: String::new(), http };
        let output = server.child.stdout.take().ok_or("no stdout")?;
        let mut line = String::new();
        BufReader::new(output).read_line(&mut line)?;
        let base = line.trim().strip_prefix("listening on ").ok_or("server did not start")?;
        base.clone_into(&mut server.base);
        Ok(server)
    }

    pub async fn post(&self, workspace: usize, path: &str, body: &Value) -> Result<Response> {
        self.post_as(&token(tenant(workspace)), path, body).await
    }

    pub async fn post_as(&self, token: &str, path: &str, body: &Value) -> Result<Response> {
        let request = self.http.post(format!("{}{path}", self.base));
        Ok(request.bearer_auth(token).json(body).send().await?)
    }

    pub async fn get(&self, workspace: usize, path: &str) -> Result<Response> {
        let request = self.http.get(format!("{}{path}", self.base));
        Ok(request.bearer_auth(token(tenant(workspace))).send().await?)
    }

    pub async fn capture(&self, workspace: usize, content: &Value) -> Result<Uuid> {
        let reply = self.send_feedback(workspace, content).await?;
        let id = reply.get("event_id").and_then(Value::as_str).ok_or("no event_id")?;
        Ok(Uuid::parse_str(id)?)
    }

    /// Captures feedback, and returns the whole reply.
    pub async fn send_feedback(&self, workspace: usize, content: &Value) -> Result<Value> {
        let body = json!({
            "scope": scope(workspace),
            "modality": "feedback",
            "content": content,
            "context": { "observed_at": "2026-12-23T06:00:00Z", "labels": ["review"] },
            "idempotency_key": Uuid::now_v7(),
        });
        let response = self.post(workspace, "/v1/experience?wait=captured", &body).await?;
        if response.status() != 202 {
            return Err(format!("capture returned {}", response.status()).into());
        }
        Ok(response.json().await?)
    }

    /// The events found, or `None` for any answer but a complete one.
    pub async fn recall(&self, workspace: usize, query: &str) -> Result<Option<Vec<Value>>> {
        Ok(self.ask(workspace, query).await?.map(|answer| answer.events))
    }

    pub async fn ask(&self, workspace: usize, query: &str) -> Result<Option<Answer>> {
        let body = json!({ "scope": scope(workspace), "query": query });
        let response = self.post(workspace, "/v1/recall", &body).await?;
        if response.status() != 200 {
            return Ok(None);
        }
        Ok(answer(response.json().await?))
    }

    /// One answer for each workspace, which must all be of one tenant.
    pub async fn ask_batch(
        &self, workspaces: &[usize], query: &str,
    ) -> Result<Option<Vec<Answer>>> {
        let scopes: Vec<String> = workspaces.iter().copied().map(scope).collect();
        let body = json!({ "scopes": scopes, "query": query });
        let first = workspaces.first().copied().ok_or("no workspace")?;
        let response = self.post(first, "/v1/recall/batch", &body).await?;
        if response.status() != 200 {
            return Ok(None);
        }
        let mut reply: Value = response.json().await?;
        let results = reply.get_mut("results").and_then(Value::as_array_mut);
        let answers: Option<Vec<Answer>> = results
            .and_then(|results| results.iter_mut().map(|entry| answer(entry.take())).collect());
        Ok(answers.filter(|answers| answers.len() == workspaces.len()))
    }

    /// Waits as long as V11 lets a restore take. The gate says whether that was too long.
    pub async fn wait_searchable(&self) -> Result<()> {
        self.wait_searchable_in(0).await
    }

    /// Of a server that need not have the tenant of the first workspace.
    pub async fn wait_searchable_in(&self, workspace: usize) -> Result<()> {
        let started = Instant::now();
        while self.recall(workspace, "a").await?.is_none() {
            if started.elapsed() > 16 * HANG_TIMEOUT {
                return Err("the server never became searchable".into());
            }
            sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    }

    /// How long the server has used a CPU so far.
    #[allow(clippy::cast_precision_loss)]
    pub fn cpu_seconds(&self) -> Result<f64> {
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", self.child.id()))?;
        // The name before may have spaces. Then the 12th and 13th are for its own code and for
        // the system, in hundredths of a second.
        let (_, rest) = stat.rsplit_once(')').ok_or("no process times")?;
        let used = rest.split_whitespace().skip(11).take(2).map(str::parse::<u64>);
        Ok(used.sum::<std::result::Result<u64, _>>()? as f64 / 100.0)
    }

    pub fn peak_rss_kib(&self) -> Result<u64> {
        let status = std::fs::read_to_string(format!("/proc/{}/status", self.child.id()))?;
        let line = status.lines().find(|line| line.starts_with("VmHWM:")).ok_or("no VmHWM")?;
        Ok(line.split_whitespace().nth(1).ok_or("no VmHWM value")?.parse()?)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Runs `work` for `0..count`, each at its due time, by at most [`CLIENTS`] at
/// once. The due time is passed on, so that a slow server cannot hide the wait
/// it causes.
pub async fn paced<T: Send + 'static, F: Future<Output = Result<T>> + Send>(
    count: usize, per_second: u32, work: impl Fn(usize, Instant) -> F + Send + Sync + 'static,
) -> Result<Vec<T>> {
    paced_while(move |index| index < count, per_second, work).await
}

/// Like [`paced`], for as long as `more` holds for the next number.
pub async fn paced_while<T: Send + 'static, F: Future<Output = Result<T>> + Send>(
    more: impl Fn(usize) -> bool + Send + Sync + 'static, per_second: u32,
    work: impl Fn(usize, Instant) -> F + Send + Sync + 'static,
) -> Result<Vec<T>> {
    let more = Arc::new(more);
    let (next, work) = (Arc::new(AtomicUsize::new(0)), Arc::new(work));
    let start = Instant::now();
    let mut clients = JoinSet::new();
    for _ in 0..CLIENTS {
        let (next, work, more) = (Arc::clone(&next), Arc::clone(&work), Arc::clone(&more));
        clients.spawn(async move {
            let mut results = Vec::new();
            loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                if !more(index) {
                    return Ok::<_, Box<dyn std::error::Error + Send + Sync>>(results);
                }
                let due = start + Duration::from_secs(1) * u32::try_from(index)? / per_second;
                sleep_until(due).await;
                results.push(work(index, due).await?);
            }
        });
    }
    let mut results = Vec::new();
    while let Some(finished) = clients.join_next().await {
        results.extend(finished??);
    }
    Ok(results)
}

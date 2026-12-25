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

use crate::Result;
use crate::data::{scope, tenant, token};

/// Far above any acceptable time. A server that hangs must fail the run.
pub const HANG_TIMEOUT: Duration = Duration::from_secs(60);
pub const CLIENTS: usize = 16;

pub struct Server {
    child: Child,
    base: String,
    http: Client,
}

impl Server {
    pub fn start(program: &Path, dir: &Path) -> Result<Self> {
        let child = Command::new(program)
            .args(["serve", "--listen", "127.0.0.1:0", "--data-dir"])
            .arg(dir)
            .stdout(Stdio::piped())
            .spawn()?;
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

    async fn post(&self, workspace: usize, path: &str, body: &Value) -> Result<Response> {
        let request = self.http.post(format!("{}{path}", self.base));
        Ok(request.bearer_auth(token(tenant(workspace))).json(body).send().await?)
    }

    pub async fn capture(&self, workspace: usize, content: &Value) -> Result<Uuid> {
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
        let reply: Value = response.json().await?;
        let id = reply.get("event_id").and_then(Value::as_str).ok_or("no event_id")?;
        Ok(Uuid::parse_str(id)?)
    }

    /// The events found, or `None` for any answer but a complete one.
    pub async fn recall(&self, workspace: usize, query: &str) -> Result<Option<Vec<Value>>> {
        let body = json!({ "scope": scope(workspace), "query": query });
        let response = self.post(workspace, "/v1/recall", &body).await?;
        if response.status() != 200 {
            return Ok(None);
        }
        let mut reply: Value = response.json().await?;
        let events = reply.pointer_mut("/layers/events").map(Value::take);
        Ok(events.and_then(|events| serde_json::from_value(events).ok()))
    }

    pub async fn wait_searchable(&self) -> Result<()> {
        let started = Instant::now();
        while self.recall(0, "a").await?.is_none() {
            if started.elapsed() > 10 * HANG_TIMEOUT {
                return Err("the server never became searchable".into());
            }
            sleep(Duration::from_millis(50)).await;
        }
        Ok(())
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
    let (next, work) = (Arc::new(AtomicUsize::new(0)), Arc::new(work));
    let start = Instant::now();
    let mut clients = JoinSet::new();
    for _ in 0..CLIENTS {
        let (next, work) = (Arc::clone(&next), Arc::clone(&work));
        clients.spawn(async move {
            let mut results = Vec::new();
            loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                if index >= count {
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

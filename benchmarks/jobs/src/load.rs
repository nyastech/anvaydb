use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use reqwest::Client;
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until};
use uuid::Uuid;

use crate::{Result, SCOPE, TENANTS, token};

const PER_SECOND: u32 = 5;
const HANG_TIMEOUT: Duration = Duration::from_secs(60);

/// One captured event. Its latency starts when it was due, so a slow server
/// cannot hide the wait it causes.
pub struct Arrival {
    pub event_id: Uuid,
    pub latency: Duration,
}

/// New events at a fixed rate, numbered on from the backlog.
pub struct Arrivals {
    base: String,
    first: usize,
    sent: Arc<AtomicUsize>,
    /// How many to send in all. Unlimited until the backlog is gone.
    total: watch::Sender<usize>,
    task: Option<JoinHandle<Result<Vec<Arrival>>>>,
}

impl Arrivals {
    pub fn new(base: String, first: usize) -> Self {
        let (total, _) = watch::channel(usize::MAX);
        Self { base, first, sent: Arc::default(), total, task: None }
    }

    pub fn start(&mut self) {
        let (base, first, sent) = (self.base.clone(), self.first, Arc::clone(&self.sent));
        self.task = Some(tokio::spawn(send(base, first, sent, self.total.subscribe())));
    }

    pub fn sent(&self) -> usize {
        self.sent.load(Ordering::Relaxed)
    }

    /// Sends `more` further events, then returns all of them in order.
    pub async fn finish_after(self, more: usize) -> Result<Vec<Arrival>> {
        // The one being sent now still belongs to the drain.
        self.total.send_replace(self.sent() + 1 + more);
        self.task.ok_or("arrivals were never started")?.await?
    }
}

fn body(number: usize) -> Value {
    json!({
        "scope": SCOPE,
        "modality": "feedback",
        "content": { "kind": "text", "text": format!("Rejected lead {number}: directory listing.") },
        "context": { "observed_at": "2026-12-23T06:00:00Z", "labels": ["review"] },
        "idempotency_key": format!("key-{number}"),
    })
}

async fn send(
    base: String, first: usize, sent: Arc<AtomicUsize>, total: watch::Receiver<usize>,
) -> Result<Vec<Arrival>> {
    let http = Client::builder().timeout(HANG_TIMEOUT).build()?;
    let start = Instant::now();
    let mut arrivals = Vec::new();
    while arrivals.len() < *total.borrow() {
        let index = arrivals.len();
        let due = start + Duration::from_secs(1) * u32::try_from(index)? / PER_SECOND;
        sleep_until(due).await;
        let number = first + index;
        let request = http.post(format!("{base}/v1/experience")).json(&body(number));
        let response = request.bearer_auth(token(number % TENANTS)).send().await?;
        let status = response.status();
        let bytes = response.bytes().await?;
        let latency = due.elapsed();
        if status != 202 {
            return Err(format!("capture returned {status}").into());
        }
        let reply: Value = serde_json::from_slice(&bytes)?;
        let event_id = reply.get("event_id").and_then(Value::as_str).ok_or("no event_id")?;
        arrivals.push(Arrival { event_id: Uuid::parse_str(event_id)?, latency });
        sent.fetch_add(1, Ordering::Relaxed);
    }
    Ok(arrivals)
}

pub fn percentile(sorted: &[Duration], percent: usize) -> f64 {
    let rank = (sorted.len() * percent).div_ceil(100).max(1) - 1;
    sorted.get(rank).map_or(f64::NAN, |value| value.as_secs_f64() * 1_000.0)
}

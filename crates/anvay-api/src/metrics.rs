use std::fmt::Write;
use std::sync::Arc;

use anvay_storage::{QueueStats, Store};
use anvay_worker::{Counters, Totals, now};
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::response::IntoResponse;
use axum::routing::get;
use tokio::sync::Mutex;

/// Counting reads the whole queue, so only one request at a time does it.
struct Source {
    store: Arc<Store>,
    counters: Arc<Counters>,
    turn: Arc<Mutex<()>>,
}

/// Totals for the whole server, without a login. Serve it only on an address
/// that the operator alone can reach.
pub fn router(store: Arc<Store>, counters: Arc<Counters>) -> Router {
    let source = Arc::new(Source { store, counters, turn: Arc::default() });
    Router::new().route("/metrics", get(metrics)).with_state(source)
}

fn render(stats: QueueStats, totals: Totals, writable: bool) -> String {
    let mut text = String::new();
    let mut family = |name: &str, kind: &str, help: &str, rows: &[(&str, String)]| {
        // Writing to a string cannot fail.
        let _ = writeln!(text, "# HELP {name} {help}\n# TYPE {name} {kind}");
        for (labels, value) in rows {
            let _ = writeln!(text, "{name}{labels} {value}");
        }
    };
    let age = stats.oldest.map_or(0, |oldest| (now().as_micros() - oldest.as_micros()).max(0));
    let age = format!("{}.{:06}", age / 1_000_000, age % 1_000_000);
    let rows = [
        ("{state=\"ready\"}", stats.ready.to_string()),
        ("{state=\"delayed\"}", stats.delayed.to_string()),
        ("{state=\"leased\"}", stats.leased.to_string()),
        ("{state=\"failed\"}", stats.failed.to_string()),
    ];
    family("anvay_jobs", "gauge", "Jobs that are not finished, by state.", &rows);
    let name = "anvay_oldest_job_age_seconds";
    family(name, "gauge", "Age of the oldest unfinished job.", &[("", age)]);
    let writable = u8::from(writable).to_string();
    family("anvay_store_writable", "gauge", "0 after a storage failure.", &[("", writable)]);
    for (name, help, value) in [
        ("anvay_job_attempts_total", "Attempts started.", totals.claimed),
        ("anvay_jobs_completed_total", "Jobs completed.", totals.completed),
        ("anvay_job_retries_total", "Failed attempts to be tried again.", totals.retried),
        ("anvay_jobs_failed_total", "Jobs given up on.", totals.failed),
        ("anvay_jobs_released_total", "Attempts given back at a stop.", totals.released),
        ("anvay_job_results_rejected_total", "Results that came too late.", totals.rejected),
    ] {
        family(name, "counter", help, &[("", value.to_string())]);
    }
    text
}

async fn metrics(State(source): State<Arc<Source>>) -> impl IntoResponse {
    let turn = Arc::clone(&source.turn).lock_owned().await;
    let store = Arc::clone(&source.store);
    let stats = tokio::task::spawn_blocking(move || {
        // Held by the count itself: a disconnected client must not free it early.
        let _turn = turn;
        store.queue_stats(now())
    })
    .await;
    if let Ok(Ok(stats)) = stats {
        let text = render(stats, source.counters.totals(), source.store.is_writable());
        Ok(([(CONTENT_TYPE, "text/plain; version=0.0.4")], text))
    } else {
        tracing::error!("the job queue could not be counted");
        Err(StatusCode::SERVICE_UNAVAILABLE)
    }
}

use std::fmt::Write;
use std::sync::Arc;

use anvay_core::Timestamp;
use anvay_embedding::{Calls, Totals as Embedded};
use anvay_index::{IndexError, TextIndex};
use anvay_storage::{Copied, Pending, QueueStats, Store, StoreError};
use anvay_worker::{Counters, Totals, now};
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::response::IntoResponse;
use axum::routing::get;
use tokio::sync::Mutex;

use crate::Models;
use crate::backups::Progress;

/// Counting reads the whole queue, so only one request at a time does it.
struct Source {
    store: Arc<Store>,
    counters: Arc<Counters>,
    index: Arc<TextIndex>,
    models: Models,
    turn: Arc<Mutex<()>>,
    /// When the newest checkpoint was made, if there are to be any.
    made: Option<Progress>,
}

/// Totals for the whole server, without a login. Serve it only on an address
/// that the operator alone can reach.
pub fn router(
    store: Arc<Store>, index: Arc<TextIndex>, models: Models, counters: Arc<Counters>,
    made: Option<Progress>,
) -> Router {
    let source = Arc::new(Source { store, counters, index, models, turn: Arc::default(), made });
    Router::new().route("/metrics", get(metrics)).with_state(source)
}

fn render(stats: QueueStats, lag: Option<u64>, totals: Totals, writable: bool) -> String {
    let mut text = String::new();
    let mut family = |name: &str, kind: &str, help: &str, rows: &[(&str, String)]| {
        // Writing to a string cannot fail.
        let _ = writeln!(text, "# HELP {name} {help}\n# TYPE {name} {kind}");
        for (labels, value) in rows {
            let _ = writeln!(text, "{name}{labels} {value}");
        }
    };
    let age = age(stats.oldest);
    let rows = [
        ("{state=\"ready\"}", stats.ready.to_string()),
        ("{state=\"delayed\"}", stats.delayed.to_string()),
        ("{state=\"leased\"}", stats.leased.to_string()),
        ("{state=\"failed\"}", stats.failed.to_string()),
    ];
    family("anvay_jobs", "gauge", "Jobs that are not finished, by state.", &rows);
    let name = "anvay_oldest_job_age_seconds";
    family(name, "gauge", "Age of the oldest unfinished job.", &[("", age)]);
    let ready = u8::from(lag.is_some()).to_string();
    family("anvay_text_index_ready", "gauge", "0 while it is being rebuilt.", &[("", ready)]);
    // Left out while there is no index, since any number would mislead.
    if let Some(lag) = lag {
        let name = "anvay_text_index_lag_changes";
        family(name, "gauge", "Changes not searchable yet.", &[("", lag.to_string())]);
    }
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

fn render_erasures(waiting: usize, oldest: Option<Timestamp>) -> String {
    let age = age(oldest);
    format!(
        "# HELP anvay_erasures_unfinished Erasures whose data is not removed from all files.\n\
         # TYPE anvay_erasures_unfinished gauge\nanvay_erasures_unfinished {waiting}\n\
         # HELP anvay_oldest_erasure_age_seconds Age of the oldest unfinished erasure.\n\
         # TYPE anvay_oldest_erasure_age_seconds gauge\nanvay_oldest_erasure_age_seconds {age}\n"
    )
}

/// Nothing without a ledger outside the store.
fn render_backups(store: &Store, made: Option<&Progress>) -> Result<String, StoreError> {
    if !store.expects_stored() {
        return Ok(String::new());
    }
    let Pending { changes, since } = store.pending_control()?;
    let mut rows = vec![
        ("anvay_ledger_pending_changes", "Changes not stored outside yet.", changes.to_string()),
        ("anvay_ledger_oldest_pending_age_seconds", "Age of the oldest of them.", age(since)),
    ];
    // Left out while there is none, since any age would mislead.
    if let Some(newest) = made.and_then(Progress::newest) {
        rows.push(("anvay_checkpoint_age_seconds", "Age of the newest one.", age(Some(newest))));
    }
    let mut text = String::new();
    for (name, help, value) in rows {
        let _ = writeln!(text, "# HELP {name} {help}\n# TYPE {name} gauge\n{name} {value}");
    }
    Ok(text)
}

/// Seconds since then, or 0 without a time.
fn age(since: Option<Timestamp>) -> String {
    let age = since.map_or(0, |since| (now().as_micros() - since.as_micros()).max(0));
    format!("{}.{:06}", age / 1_000_000, age % 1_000_000)
}

/// Nothing without a provider.
fn render_embeddings(lag: u64, totals: Embedded, copied: Copied) -> String {
    let Embedded { embedded, skipped, failures } = totals;
    let Copied { bytes, searches, declined, .. } = copied;
    let mut text = String::new();
    for (name, kind, help, value) in [
        ("anvay_embedding_lag_changes", "gauge", "Changes without a vector yet.", lag),
        ("anvay_embedded_events_total", "counter", "Events given a vector.", embedded),
        ("anvay_embedding_skipped_total", "counter", "Events the provider refused.", skipped),
        ("anvay_embedding_failures_total", "counter", "Steps to be tried again.", failures),
        ("anvay_vector_copy_bytes", "gauge", "Memory for faster search.", bytes as u64),
        ("anvay_vector_copy_searches_total", "counter", "Searches made faster by it.", searches),
        ("anvay_vector_copy_declined_total", "counter", "Searches it did not help.", declined),
    ] {
        let _ = writeln!(text, "# HELP {name} {help}\n# TYPE {name} {kind}\n{name} {value}");
    }
    text
}

fn render_suggestions(calls: Calls) -> String {
    let Calls { made, failed } = calls;
    let (all, failures) = ("anvay_suggestion_calls_total", "anvay_suggestion_failures_total");
    format!(
        "# HELP {all} Calls to the model that suggests reviews.\n# TYPE {all} counter\n{all} {made}\n\
         # HELP {failures} Those without a usable answer.\n# TYPE {failures} counter\n{failures} {failed}\n"
    )
}

async fn metrics(State(source): State<Arc<Source>>) -> impl IntoResponse {
    let turn = Arc::clone(&source.turn).lock_owned().await;
    let store = Arc::clone(&source.store);
    let index = Arc::clone(&source.index);
    let embeddings = source.models.embeddings.clone();
    let made = source.made.clone();
    let stats = tokio::task::spawn_blocking(move || {
        // Held by the count itself: a disconnected client must not free it early.
        let _turn = turn;
        let embedding = match embeddings {
            Some(embeddings) => {
                render_embeddings(embeddings.lag()?, embeddings.totals(), store.copied_vectors())
            }
            None => String::new(),
        };
        let unfinished = store.unfinished_erasures()?;
        let oldest = unfinished.iter().map(|waiting| waiting.erasure.requested_at).min();
        let more = render_erasures(unfinished.len() + store.damaged_erasures()?.len(), oldest)
            + &embedding
            + &render_backups(&store, made.as_ref())?;
        Ok::<_, IndexError>((store.queue_stats(now())?, index.lag()?, more))
    })
    .await;
    if let Ok(Ok((stats, lag, more))) = stats {
        let text = render(stats, lag, source.counters.totals(), source.store.is_writable());
        let calls = source.models.suggester.as_ref().map(|suggester| suggester.calls());
        let text = text + &more + &calls.map_or_else(String::new, render_suggestions);
        Ok(([(CONTENT_TYPE, "text/plain; version=0.0.4")], text))
    } else {
        tracing::error!("the job queue or the index lag could not be counted");
        Err(StatusCode::SERVICE_UNAVAILABLE)
    }
}

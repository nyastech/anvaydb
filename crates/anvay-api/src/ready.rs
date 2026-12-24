use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde_json::{Value, json};
use tokio::sync::{Mutex, OwnedMutexGuard};

use crate::AppState;

const PROBE_INTERVAL: Duration = Duration::from_secs(1);

/// The last durable probe. The route needs no credentials, so its synced write
/// runs at most once per interval however often it is called.
#[derive(Clone, Default)]
pub struct Readiness(Arc<Mutex<Option<(Instant, bool)>>>);

impl Readiness {
    async fn check(&self, state: &AppState) -> bool {
        let last = Arc::clone(&self.0).lock_owned().await;
        let recent = last.filter(|(at, _)| at.elapsed() < PROBE_INTERVAL);
        let ready = if let Some((_, ready)) = recent {
            drop(last);
            ready
        } else {
            // A separate task finishes and records the probe, holding the lock,
            // even if this client disconnects.
            tokio::spawn(probe(state.clone(), last)).await.unwrap_or(false)
        };
        ready && state.store.is_writable()
    }
}

async fn probe(state: AppState, mut last: OwnedMutexGuard<Option<(Instant, bool)>>) -> bool {
    let ready = state.storage(anvay_storage::Store::check_ready).await.is_ok();
    *last = Some((Instant::now(), ready));
    ready
}

pub async fn ready(State(state): State<AppState>) -> (StatusCode, Json<Value>) {
    if state.readiness.check(&state).await {
        (StatusCode::OK, Json(json!({ "status": "ready" })))
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "status": "not_ready" })))
    }
}

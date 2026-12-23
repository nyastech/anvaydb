use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::AppState;

const PROBE_INTERVAL: Duration = Duration::from_secs(1);

/// The last durable probe. The route needs no credentials, so its synced write
/// runs at most once per interval however often it is called.
#[derive(Default)]
pub struct Readiness(Mutex<Option<(Instant, bool)>>);

impl Readiness {
    async fn check(&self, state: &AppState) -> bool {
        let mut last = self.0.lock().await;
        let ready = match *last {
            Some((at, ready)) if at.elapsed() < PROBE_INTERVAL => ready,
            _ => {
                let ready = state.storage(anvay_storage::Store::check_ready).await.is_ok();
                *last = Some((Instant::now(), ready));
                ready
            }
        };
        drop(last);
        ready && state.store.is_writable()
    }
}

pub async fn ready(State(state): State<AppState>) -> (StatusCode, Json<Value>) {
    if state.readiness.check(&state).await {
        (StatusCode::OK, Json(json!({ "status": "ready" })))
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "status": "not_ready" })))
    }
}

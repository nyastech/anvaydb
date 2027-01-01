//! HTTP routes for `AnvayDB`.

mod access;
mod auth;
mod backups;
mod beliefs;
mod containers;
mod embedder;
mod erasures;
mod error;
mod events;
mod facts;
mod indexer;
mod jobs;
mod limits;
mod metrics;
mod numbers;
mod object;
mod purger;
mod ready;
mod recall;
mod replies;
mod serve;
mod suggestions;
mod tls;

use std::sync::Arc;

use anvay_embedding::{Embeddings, Suggester};
use anvay_index::TextIndex;
use anvay_recall::Recall;
use anvay_storage::{Store, StoreError};
use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::http::HeaderValue;
use axum::http::header::CACHE_CONTROL;
use axum::middleware::map_response;
use axum::response::Response;
use axum::routing::{get, post};
use tokio::sync::Semaphore;

pub use crate::access::{
    AccessCommand, AccessSocket, DEMO_TENANT, Token, ask_server, run_access_command,
};
pub use crate::backups::{Asked, BackupCommand, Backups, Request, try_back_up};
use crate::error::ApiError;
pub use crate::limits::Limits;
use crate::ready::Readiness;
use crate::replies::Replies;
pub use crate::serve::{Config, ServeError, serve};
pub use crate::tls::{Tls, TlsError};

/// Largest accepted request body.
pub const MAX_BODY_BYTES: usize = 1024 * 1024;
/// Largest accepted recall request.
const MAX_RECALL_BYTES: usize = 64 * 1024;
/// Largest accepted request about facts.
const MAX_FACT_BYTES: usize = 64 * 1024;
/// Storage calls block, so only this many run at once. The rest wait.
const MAX_STORAGE_CALLS: usize = 64;

/// Captures whose bodies may be in memory at once. Writes are serialized, so
/// more would only use memory. The rest wait before their bodies are read.
const MAX_CAPTURES: usize = 16;
/// Lookups that may read an event at once. Each holds a few copies of its text,
/// and keeps a processor busy, so more would not be faster.
const MAX_LOOKUPS: usize = 16;
/// Recalls that may run at once. One can decode many events, but only one at a
/// time.
const MAX_RECALLS: usize = 8;

/// The optional models of a server. Without them, texts and queries are never sent anywhere.
#[derive(Clone, Default)]
pub struct Models {
    pub embeddings: Option<Arc<Embeddings>>,
    pub suggester: Option<Arc<Suggester>>,
}

#[derive(Clone)]
struct AppState {
    store: Arc<Store>,
    storage_calls: Arc<Semaphore>,
    captures: Arc<Semaphore>,
    lookups: Arc<Semaphore>,
    recalls: Arc<Semaphore>,
    recall: Recall,
    index: Arc<TextIndex>,
    embeddings: Option<Arc<Embeddings>>,
    suggester: Option<Arc<Suggester>>,
    /// Places for calls to the model that suggests reviews.
    suggestions: Arc<Replies>,
    replies: Arc<Replies>,
    readiness: Readiness,
}

impl AppState {
    fn new(store: Arc<Store>, index: Arc<TextIndex>, models: Models, limits: Limits) -> Self {
        Self {
            recall: Recall::new(Arc::clone(&store), Arc::clone(&index)),
            recalls: Arc::new(Semaphore::new(MAX_RECALLS)),
            replies: Arc::new(Replies::new(limits)),
            index,
            embeddings: models.embeddings,
            suggester: models.suggester,
            suggestions: Arc::new(suggestions::places()),
            store,
            storage_calls: Arc::new(Semaphore::new(MAX_STORAGE_CALLS)),
            captures: Arc::new(Semaphore::new(MAX_CAPTURES)),
            lookups: Arc::new(Semaphore::new(MAX_LOOKUPS)),
            readiness: Readiness::default(),
        }
    }

    /// Runs a blocking storage call off the async threads.
    async fn storage<T: Send + 'static>(
        &self, call: impl FnOnce(&Store) -> Result<T, StoreError> + Send + 'static,
    ) -> Result<T, ApiError> {
        let permit = Arc::clone(&self.storage_calls)
            .acquire_owned()
            .await
            .map_err(|_| ApiError::unavailable())?;
        let store = Arc::clone(&self.store);
        tokio::task::spawn_blocking(move || {
            // Held by the call itself: a disconnected client must not free it early.
            let _permit = permit;
            call(&store)
        })
        .await
        .map_err(|_| ApiError::unavailable())?
        .map_err(ApiError::from)
    }
}

/// A cached copy would skip the access check, even after access was revoked.
async fn forbid_caching(mut response: Response) -> Response {
    response.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

pub fn router(store: Arc<Store>, index: Arc<TextIndex>, models: Models, limits: Limits) -> Router {
    let state = AppState::new(store, index, models, limits);
    Router::new()
        .route("/v1/admin/ready", get(ready::ready))
        .route("/v1/experience", post(events::capture))
        .route("/v1/recall", post(recall::recall).layer(DefaultBodyLimit::max(MAX_RECALL_BYTES)))
        .route(
            "/v1/recall/batch",
            post(recall::recall_batch).layer(DefaultBodyLimit::max(MAX_RECALL_BYTES)),
        )
        .route("/v1/facts", post(facts::record).layer(DefaultBodyLimit::max(MAX_FACT_BYTES)))
        .route(
            "/v1/facts/correct",
            post(facts::correct).layer(DefaultBodyLimit::max(MAX_FACT_BYTES)),
        )
        .route("/v1/facts/ask", post(facts::ask).layer(DefaultBodyLimit::max(MAX_FACT_BYTES)))
        .route(
            "/v1/beliefs/promote",
            post(beliefs::promote).layer(DefaultBodyLimit::max(MAX_FACT_BYTES)),
        )
        .route("/v1/beliefs/{belief_id}", get(beliefs::lookup))
        .route("/v1/events/erase", post(erasures::erase))
        .route("/v1/erasures/{erasure_id}", get(erasures::status))
        .route("/v1/events/{event_id}", get(events::lookup))
        .route("/v1/events/{event_id}/status", get(jobs::status))
        .route("/v1/events/{event_id}/replay", post(jobs::replay))
        .route("/v1/events/{event_id}/suggest-reviews", post(suggestions::suggest))
        .route("/v1/jobs/failed", get(jobs::failed))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(map_response(forbid_caching))
        .with_state(state)
}

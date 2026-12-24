#![allow(dead_code)] // Each test file uses its own part of these helpers.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anvay_core::{
    Action, CaptureRequest, Content, Grant, Modality, Principal, ScopePath, Timestamp,
};
use anvay_embedding::{Embeddings, Progress, Provider, Settings};
use anvay_storage::{Identity, Options, Store, VectorSpace};
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::{Value, json};
use uuid::Uuid;

pub const NOW: Timestamp = Timestamp::from_micros(1_790_000_000_000_000);
pub const DIMENSION: usize = 32;
pub const KEY: &str = "secret-provider-key";

/// What the fake provider does with a request.
#[derive(Clone)]
pub enum Behaviour {
    Work,
    /// Always this status and body.
    Answer(u16, String),
    /// Refuses a request if any of its texts contains this.
    RefuseText(&'static str),
    Hang,
}

pub struct Fake {
    pub behaviour: Mutex<Behaviour>,
    /// The texts of every request, in order.
    pub requests: Mutex<Vec<Vec<String>>>,
    pub url: String,
}

/// The same words always give the same vector.
pub fn embed(text: &str) -> Vec<f32> {
    let mut sum = vec![0.0; DIMENSION];
    for word in text.split_whitespace() {
        let hash = word.bytes().fold(7_usize, |hash, byte| hash * 31 % 9_973 + usize::from(byte));
        sum[hash % DIMENSION] += 1.0;
    }
    sum
}

async fn answer(
    State(fake): State<Arc<Fake>>, headers: HeaderMap, Json(body): Json<Value>,
) -> Response {
    let texts: Vec<String> = serde_json::from_value(body["input"].clone()).unwrap();
    fake.requests.lock().unwrap().push(texts.clone());
    if headers["authorization"] != format!("Bearer {KEY}") {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let behaviour = fake.behaviour.lock().unwrap().clone();
    match behaviour {
        Behaviour::Answer(status, body) => {
            return (StatusCode::from_u16(status).unwrap(), body).into_response();
        }
        Behaviour::RefuseText(bad) if texts.iter().any(|text| text.contains(bad)) => {
            return StatusCode::BAD_REQUEST.into_response();
        }
        Behaviour::Hang => std::future::pending::<()>().await,
        _ => {}
    }
    let item = |(index, text): (usize, &String)| json!({"index": index, "embedding": embed(text)});
    // The order of the answer is not promised.
    let data: Vec<_> = texts.iter().enumerate().rev().map(item).collect();
    Json(json!({ "data": data })).into_response()
}

pub async fn provider() -> Arc<Fake> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fake = Arc::new(Fake {
        behaviour: Mutex::new(Behaviour::Work),
        requests: Mutex::default(),
        url: format!("http://{}/embeddings", listener.local_addr().unwrap()),
    });
    let app = axum::Router::new().route("/embeddings", post(answer)).with_state(fake.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    fake
}

impl Fake {
    pub fn set(&self, behaviour: Behaviour) {
        *self.behaviour.lock().unwrap() = behaviour;
    }

    pub fn settings(&self) -> Settings {
        let space = VectorSpace { model: "test".into(), version: "1".into(), dimension: DIMENSION };
        Settings { url: self.url.clone(), key: Some(KEY.into()), space, minimum_similarity: 0.0 }
    }

    pub fn connect(&self, store: &Arc<Store>) -> Embeddings {
        connect(store, self.settings())
    }
}

pub fn connect(store: &Arc<Store>, settings: Settings) -> Embeddings {
    Embeddings::new(Arc::clone(store), Provider::new(settings).unwrap()).unwrap()
}

pub fn open(dir: &Path) -> Arc<Store> {
    Arc::new(Store::open(dir, Options { vectors: true, ..Options::default() }).unwrap())
}

pub fn scope() -> ScopePath {
    ScopePath::parse("org:demo/ws:a").unwrap()
}

pub fn tenant(store: &Store, token: &str) -> Identity {
    let principal = Principal::parse("agent:test").unwrap();
    let grant = Grant {
        principal: principal.clone(),
        scope: scope(),
        action: Action::Capture,
        expires_at: None,
        revoked: false,
    };
    store.provision(Uuid::now_v7(), &principal, token, &[grant]).unwrap();
    store.authenticate(token, NOW).unwrap()
}

pub fn text(text: &str) -> Content {
    Content::Text { text: text.into() }
}

pub fn capture(store: &Store, caller: &Identity, words: &str) -> Uuid {
    let request = CaptureRequest {
        scope: scope(),
        modality: Modality::Feedback,
        content: text(words),
        observed_at: NOW,
        labels: Vec::new(),
        idempotency_key: None,
    };
    store.capture(caller, &request, || NOW).unwrap().event_id
}

pub async fn catch_up(embeddings: &Embeddings) {
    while embeddings.step().await.unwrap() != Progress::Idle {}
}

/// The events most similar to `query`, best first.
pub async fn find(
    store: &Store, embeddings: &Embeddings, caller: &Identity, query: &str,
) -> Vec<Uuid> {
    let query = embeddings.query(query, Duration::from_secs(5)).await.unwrap();
    let nearest = store.nearest(embeddings.set(), caller.tenant(), &scope(), &query, 9, 0.0);
    nearest.unwrap().found.iter().map(|near| near.event_id).collect()
}

//! An embedding provider for tests. Words for the same thing get the same vector.
#![allow(dead_code)] // Each test file uses its own part of these helpers.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::{Value, json};
use tokio::time::sleep;

pub const DIMENSION: usize = 64;
pub const KEY: &str = "secret-provider-key";

#[derive(Clone, Copy)]
pub enum Behaviour {
    Work,
    /// Works after this long.
    Slow(Duration),
    Status(u16),
    /// Works for this text, and fails for all others.
    Only(&'static str),
}

pub struct Provider {
    pub behaviour: Mutex<Behaviour>,
    pub requests: Mutex<Vec<Vec<String>>>,
    pub url: String,
}

pub fn embed(text: &str) -> Vec<f32> {
    let mut sum = vec![0.0; DIMENSION];
    for word in text.split_whitespace() {
        let word = if word == "automobile" { "car" } else { word };
        let hash = word.bytes().fold(7_usize, |hash, byte| hash * 31 % 9_973 + usize::from(byte));
        sum[hash % DIMENSION] += 1.0;
    }
    sum
}

async fn answer(
    State(provider): State<Arc<Provider>>, headers: HeaderMap, Json(body): Json<Value>,
) -> Response {
    let texts: Vec<String> = serde_json::from_value(body["input"].clone()).unwrap();
    provider.requests.lock().unwrap().push(texts.clone());
    assert_eq!(headers["authorization"], format!("Bearer {KEY}"));
    let behaviour = *provider.behaviour.lock().unwrap();
    match behaviour {
        Behaviour::Work => {}
        Behaviour::Slow(time) => sleep(time).await,
        Behaviour::Only(text) if texts == [text] => {}
        Behaviour::Only(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        Behaviour::Status(status) => return StatusCode::from_u16(status).unwrap().into_response(),
    }
    let item = |(index, text): (usize, &String)| json!({"index": index, "embedding": embed(text)});
    Json(json!({ "data": texts.iter().enumerate().map(item).collect::<Vec<_>>() })).into_response()
}

impl Provider {
    pub async fn start() -> Arc<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider = Arc::new(Self {
            behaviour: Mutex::new(Behaviour::Work),
            requests: Mutex::default(),
            url: format!("http://{}/embeddings", listener.local_addr().unwrap()),
        });
        let app =
            axum::Router::new().route("/embeddings", post(answer)).with_state(provider.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        provider
    }

    pub fn set(&self, behaviour: Behaviour) {
        *self.behaviour.lock().unwrap() = behaviour;
    }

    /// The server options that use this provider.
    pub fn configure(&self, command: &mut std::process::Command) {
        command
            .env("ANVAY_EMBEDDING_URL", &self.url)
            .env("ANVAY_EMBEDDING_MODEL", "test")
            .env("ANVAY_EMBEDDING_DIMENSION", DIMENSION.to_string())
            .env("ANVAY_EMBEDDING_KEY", KEY);
    }

    /// How often this exact text was sent.
    pub fn sent(&self, text: &str) -> usize {
        self.requests.lock().unwrap().iter().flatten().filter(|sent| *sent == text).count()
    }
}

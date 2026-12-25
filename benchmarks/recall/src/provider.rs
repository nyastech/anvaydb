//! An embedding provider without a model. Every word has its own direction, so
//! texts that share words are close.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anvay_storage::VectorSpace;
use axum::Json;
use axum::extract::State;
use axum::routing::post;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::time::sleep;

use crate::Result;
use crate::data::Random;

pub const DIMENSION: usize = 1_536;

pub fn space() -> VectorSpace {
    VectorSpace { model: "bench".into(), version: "1".into(), dimension: DIMENSION }
}

/// A direction that depends only on `name`.
pub fn direction(name: &str, dimension: usize) -> Vec<f32> {
    let seed = name.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
    });
    let mut random = Random::new(seed);
    let number = |_| {
        let value =
            i16::from_le_bytes([random.next().to_le_bytes()[0], random.next().to_le_bytes()[1]]);
        f32::from(value) / 32_768.0
    };
    (0..dimension).map(number).collect()
}

pub fn add(sum: &mut [f32], direction: &[f32], weight: f32) {
    for (sum, number) in sum.iter_mut().zip(direction) {
        *sum += weight * number;
    }
}

/// Remembers the direction of every word it has seen.
#[derive(Default)]
pub struct Embedder(Mutex<HashMap<String, Arc<Vec<f32>>>>);

impl Embedder {
    fn word(&self, word: &str) -> Arc<Vec<f32>> {
        let mut known = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(direction) = known.get(word) {
            return Arc::clone(direction);
        }
        let new = Arc::new(direction(word, DIMENSION));
        known.insert(word.to_owned(), Arc::clone(&new));
        new
    }

    pub fn embed(&self, text: &str) -> Vec<f32> {
        let mut sum = vec![0.0; DIMENSION];
        for word in text.split_whitespace() {
            add(&mut sum, &self.word(word), 1.0);
        }
        sum
    }
}

struct Shared {
    embedder: Embedder,
    delay: Duration,
}

async fn answer(State(shared): State<Arc<Shared>>, Json(body): Json<Value>) -> Json<Value> {
    sleep(shared.delay).await;
    let texts = body.get("input").and_then(Value::as_array).cloned().unwrap_or_default();
    let item = |(index, text): (usize, &Value)| {
        let embedding = shared.embedder.embed(text.as_str().unwrap_or_default());
        json!({ "index": index, "embedding": embedding })
    };
    Json(json!({ "data": texts.iter().enumerate().map(item).collect::<Vec<_>>() }))
}

/// Starts a provider that takes `delay` for each call, and returns its address.
pub async fn start(delay: Duration) -> Result<String> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/embeddings", listener.local_addr()?);
    let shared = Arc::new(Shared { embedder: Embedder::default(), delay });
    let app = axum::Router::new().route("/embeddings", post(answer)).with_state(shared);
    tokio::spawn(axum::serve(listener, app).into_future());
    Ok(url)
}

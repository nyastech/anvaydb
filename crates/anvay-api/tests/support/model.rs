//! A stand-in for a model that suggests reviews. The test controls what it says.
#![allow(dead_code)] // Each test file uses its own part of these helpers.

use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anvay_embedding::{Suggester, SuggestionSettings};
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::{Value, json};
use tokio::sync::Notify;

pub const KEY: &str = "secret-model-key";
pub const NAME: &str = "stand-in";

#[derive(Clone)]
pub enum Behaviour {
    /// Says this.
    Say(String),
    /// Answers this status and body.
    Answer(u16, String),
    Redirect(String),
    /// Says this once it is released.
    Wait(String),
}

pub struct Model {
    behaviour: Mutex<Behaviour>,
    pub requests: Mutex<Vec<Value>>,
    pub release: Notify,
    pub url: String,
}

/// Asha's review as the model should read it.
pub fn proposal() -> Value {
    json!({
        "subject": "Company Directories", "decision": "reject",
        "campaign": { "country": "US", "product": "payroll" }, "quote": "Please stop using them",
    })
}

/// What the model says to propose these.
pub fn list(proposals: &[Value]) -> String {
    json!({ "suggestions": proposals }).to_string()
}

fn say(words: &str) -> Response {
    Json(json!({ "choices": [{ "message": { "role": "assistant", "content": words } }] }))
        .into_response()
}

async fn answer(
    State(model): State<Arc<Model>>, headers: HeaderMap, Json(body): Json<Value>,
) -> Response {
    assert_eq!(headers["authorization"], format!("Bearer {KEY}"));
    model.requests.lock().unwrap().push(body);
    let behaviour = model.behaviour.lock().unwrap().clone();
    match behaviour {
        Behaviour::Say(words) => say(&words),
        Behaviour::Answer(status, body) => {
            (StatusCode::from_u16(status).unwrap(), body).into_response()
        }
        Behaviour::Redirect(url) => {
            (StatusCode::TEMPORARY_REDIRECT, [("location", url)]).into_response()
        }
        Behaviour::Wait(words) => {
            model.release.notified().await;
            say(&words)
        }
    }
}

impl Model {
    pub async fn start() -> Arc<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model = Arc::new(Self {
            behaviour: Mutex::new(Behaviour::Say(list(&[proposal()]))),
            requests: Mutex::default(),
            release: Notify::new(),
            url: format!("http://{}/chat/completions", listener.local_addr().unwrap()),
        });
        let app =
            axum::Router::new().route("/chat/completions", post(answer)).with_state(model.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        model
    }

    pub fn set(&self, behaviour: Behaviour) {
        *self.behaviour.lock().unwrap() = behaviour;
    }

    pub fn calls(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    /// Returns once it has got this many requests in all.
    pub async fn wait_for(&self, calls: usize) {
        let started = Instant::now();
        while self.calls() < calls {
            assert!(started.elapsed() < Duration::from_secs(15), "{} calls", self.calls());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub fn suggester(&self) -> Suggester {
        let (url, model) = (self.url.clone(), NAME.to_owned());
        let timeout = Duration::from_secs(30);
        let settings = SuggestionSettings { url, key: Some(KEY.to_owned()), model, timeout };
        Suggester::new(settings).unwrap()
    }

    /// The server options that use this model.
    pub fn configure(&self, command: &mut Command) {
        command
            .env("ANVAY_SUGGESTION_URL", &self.url)
            .env("ANVAY_SUGGESTION_MODEL", NAME)
            .env("ANVAY_SUGGESTION_KEY", KEY);
    }
}

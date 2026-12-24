//! Recalls against a server that may have an embedding provider.
#![allow(dead_code)]

use std::path::Path;
use std::time::Duration;

use reqwest::{Client, Response};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep};

use crate::provider::Provider;
use crate::support::{SCOPE, Server, TOKEN, body, capture, command, event_id};

pub const FAR: u64 = 15;

pub fn start(dir: &Path, provider: Option<&Provider>) -> Server {
    let mut command = command(dir);
    command.args(["--profile", "demo"]).env("ANVAY_DEMO_TOKEN", TOKEN);
    if let Some(provider) = provider {
        provider.configure(&mut command);
    }
    Server::spawn(command)
}

pub async fn post(base: &str, token: &str, path: &str, body: &Value) -> Response {
    let request = Client::new().post(format!("{base}/v1/{path}")).bearer_auth(token);
    request.json(body).send().await.unwrap()
}

pub async fn ask(base: &str, query: &str) -> Value {
    let response = post(base, TOKEN, "recall", &json!({"scope": SCOPE, "query": query})).await;
    assert_eq!(response.status(), 200);
    response.json().await.unwrap()
}

pub fn ids(answer: &Value) -> Vec<String> {
    let events = answer["layers"]["events"].as_array().unwrap();
    events.iter().map(|event| event["id"].as_str().unwrap().to_owned()).collect()
}

/// Asks until the answer is as wanted.
pub async fn ask_until(base: &str, query: &str, wanted: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(FAR);
    loop {
        let response = post(base, TOKEN, "recall", &json!({"scope": SCOPE, "query": query})).await;
        let status = response.status();
        let answer: Value = response.json().await.unwrap();
        if status == 200 && wanted(&answer) {
            return answer;
        }
        assert!(Instant::now() < deadline, "{answer}");
        sleep(Duration::from_millis(20)).await;
    }
}

pub fn complete(answer: &Value) -> bool {
    answer["semantic"] == "ok" && answer["index"]["up_to_date"] == true
}

pub async fn add(base: &str, key: &str, text: &str) -> String {
    event_id(capture(base, TOKEN, &body(key, text)).await).await
}

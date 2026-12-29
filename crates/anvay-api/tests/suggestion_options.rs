//! V08b: the server executable with and without a model that suggests reviews.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

#[path = "support/model.rs"]
mod model;
mod support;

use std::fs::File;
use std::process::Command;
use std::time::{Duration, Instant};

use model::{Behaviour, KEY, Model, list, proposal};
use reqwest::{Client, Response};
use serde_json::{Value, json};
use support::{
    SCOPE, Server, TOKEN, assert_error, body, capture, command, event_id, lookup, searchable,
};
use tempfile::tempdir;

fn demo(dir: &std::path::Path) -> Command {
    let mut command = command(dir);
    command.args(["--profile", "demo"]).env("ANVAY_DEMO_TOKEN", TOKEN);
    command
}

async fn suggest(base: &str, id: &str) -> Response {
    let request = Client::new().post(format!("{base}/v1/events/{id}/suggest-reviews"));
    request.bearer_auth(TOKEN).send().await.unwrap()
}

async fn add(base: &str, key: &str) -> String {
    event_id(capture(base, TOKEN, &body(key, "Please stop using them")).await).await
}

/// Captures and recalls once, quickly.
async fn work(base: &str, key: &str) {
    let work = async {
        let id = add(base, key).await;
        assert_eq!(lookup(base, TOKEN, &id).await.status(), 200);
        let ask = json!({ "scope": SCOPE, "query": "using" });
        let request = Client::new().post(format!("{base}/v1/recall")).bearer_auth(TOKEN);
        assert_eq!(request.json(&ask).send().await.unwrap().status(), 200);
    };
    tokio::time::timeout(Duration::from_secs(2), work).await.unwrap();
}

#[tokio::test]
async fn v08b_04_without_a_model_nothing_is_sent_and_all_else_works() {
    let dir = tempdir().unwrap();
    let server = Server::start(dir.path());
    let id = add(&server.base, "1").await;
    assert_error(suggest(&server.base, &id).await, 501, "SUGGESTIONS_OFF").await;
    searchable(&server.base).await;
    work(&server.base, "2").await;
}

/// A file with all that a server writes to its log.
fn logged(command: &mut Command, dir: &std::path::Path) -> std::path::PathBuf {
    let path = dir.join("log");
    command.stderr(File::create(&path).unwrap());
    path
}

fn failures(said: &str, elsewhere: &str) -> [Behaviour; 10] {
    let good = json!({ "content": list(&[proposal()]) });
    let filtered = json!({ "choices": [{ "message": good, "finish_reason": "content_filter" }] });
    let refused = json!({ "content": list(&[proposal()]), "refusal": said });
    [
        Behaviour::Answer(500, said.to_owned()),
        Behaviour::Answer(400, said.to_owned()),
        Behaviour::Answer(401, format!("{said} {KEY}")),
        Behaviour::Answer(200, said.to_owned()),
        Behaviour::Say(said.to_owned()),
        Behaviour::Answer(200, json!({ "choices": [{ "message": refused }] }).to_string()),
        Behaviour::Answer(200, filtered.to_string()),
        Behaviour::Answer(200, "x".repeat(10_000_000)),
        Behaviour::Redirect(elsewhere.to_owned()),
        Behaviour::Wait(list(&[proposal()])),
    ]
}

#[tokio::test(flavor = "multi_thread")]
async fn v08b_08_a_model_that_fails_costs_one_call_and_is_not_quoted() {
    let (dir, logs) = (tempdir().unwrap(), tempdir().unwrap());
    let (model, elsewhere) = (Model::start().await, Model::start().await);
    let mut command = demo(dir.path());
    model.configure(&mut command);
    command.env("ANVAY_SUGGESTION_TIMEOUT", "2");
    let log = logged(&mut command, logs.path());
    let server = Server::spawn(command);
    let id = add(&server.base, "1").await;
    searchable(&server.base).await;
    let said = "words of the model";
    let failures = failures(said, &elsewhere.url);
    let count = failures.len();
    for (n, failure) in failures.into_iter().enumerate() {
        model.set(failure);
        let started = Instant::now();
        let (failed, ()) = tokio::join!(suggest(&server.base, &id), async {
            model.wait_for(n + 1).await;
            work(&server.base, &format!("during {n}")).await;
        });
        let error = assert_error(failed, 502, "MODEL_FAILED").await;
        assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
        assert!(!error.to_string().contains(said) && !error.to_string().contains(KEY));
        assert_eq!(model.calls(), n + 1, "it is asked once");
    }
    assert_eq!(elsewhere.calls(), 0, "a redirect would send the text to another address");
    model.set(Behaviour::Say(list(&[proposal()])));
    let found: Value = suggest(&server.base, &id).await.json().await.unwrap();
    assert_eq!(found["suggestions"].as_array().unwrap().len(), 1);
    drop(server);
    let log = std::fs::read_to_string(log).unwrap();
    assert_eq!(log.matches("no reviews could be suggested").count(), count);
    for private in [KEY, said, "Please stop", &model.url] {
        assert!(!log.contains(private), "{private}");
    }
}

#[test]
fn v08b_11_unusable_options_stop_the_start_before_the_store_is_touched() {
    let url =
        ("ANVAY_SUGGESTION_URL", "https://example.com/v1/chat/completions?key=secret-model-key");
    let model = ("ANVAY_SUGGESTION_MODEL", "m");
    let open = ("ANVAY_SUGGESTION_URL", "http://example.com/?key=secret-model-key");
    for options in [
        vec![url],
        vec![model],
        vec![open, model],
        vec![url, ("ANVAY_SUGGESTION_MODEL", " ")],
        vec![url, model, ("ANVAY_SUGGESTION_TIMEOUT", "0")],
        vec![url, model, ("ANVAY_SUGGESTION_TIMEOUT", "51")],
        vec![url, model, ("ANVAY_SUGGESTION_KEY", "secret-model-key\n")],
    ] {
        let dir = tempdir().unwrap();
        let data = dir.path().join("data");
        let mut command = demo(&data);
        let output = command.envs(options.clone()).stderr(std::process::Stdio::piped());
        let output = output.output().unwrap();
        assert!(!output.status.success(), "{options:?}");
        assert!(!data.exists(), "{options:?}");
        let said = String::from_utf8_lossy(&output.stderr);
        // With embeddings too, the operator has to know which settings are meant.
        assert!(said.contains("suggestion") && !said.contains(KEY), "{options:?} {said}");
    }
    let mut help = Command::new(env!("CARGO_BIN_EXE_anvaydb"));
    let help = help.args(["serve", "--help"]).envs([url, ("ANVAY_SUGGESTION_KEY", KEY)]);
    let help = String::from_utf8(help.output().unwrap().stdout).unwrap();
    assert!(help.contains("--suggestion-url") && !help.contains(KEY));
}

#[tokio::test(flavor = "multi_thread")]
async fn v08b_14_a_stop_does_not_wait_long_for_the_model() {
    let dir = tempdir().unwrap();
    let model = Model::start().await;
    let mut command = demo(dir.path());
    model.configure(&mut command);
    let server = Server::spawn(command);
    let id = add(&server.base, "1").await;
    model.set(Behaviour::Wait(list(&[proposal()])));
    let base = server.base.clone();
    let waiting = tokio::spawn(async move {
        let request = Client::new().post(format!("{base}/v1/events/{id}/suggest-reviews"));
        request.bearer_auth(TOKEN).send().await
    });
    model.wait_for(1).await;
    assert!(server.terminate(Duration::from_secs(14)).expect("it ends").success());
    waiting.await.unwrap().unwrap_err();
}

#[tokio::test(flavor = "multi_thread")]
async fn calls_and_failures_are_counted_in_the_metrics() {
    let dir = tempdir().unwrap();
    let model = Model::start().await;
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let mut command = demo(dir.path());
    model.configure(&mut command);
    command.arg("--metrics-listen").arg(port.to_string());
    let server = Server::spawn(command);
    let id = add(&server.base, "1").await;
    assert_eq!(suggest(&server.base, &id).await.status(), 200);
    model.set(Behaviour::Answer(500, String::new()));
    assert_eq!(suggest(&server.base, &id).await.status(), 502);
    let metrics = reqwest::get(format!("http://{port}/metrics")).await.unwrap();
    let metrics = metrics.text().await.unwrap();
    assert!(metrics.contains("\nanvay_suggestion_calls_total 2\n"), "{metrics}");
    assert!(metrics.contains("\nanvay_suggestion_failures_total 1\n"), "{metrics}");
}

//! Many clients at once, and what is left after the server is killed. The benchmark `scale`
//! does the same with a million events. See `verification/V05b/cases.md`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod support;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anvay_core::{Action, Grant, Principal, ScopePath};
use anvay_storage::{Options, Store};
use reqwest::Client;
use serde_json::{Value, json};
use support::{ACTOR, Server, body, command};
use tokio::task::JoinSet;
use uuid::Uuid;

/// First as many clients, and then twice as many.
const CLIENTS: [usize; 2] = [4, 8];
const ROUNDS: usize = 25;
const TOKENS: [&str; 2] = ["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"];
/// Both tenants have both, so a missing check of the tenant would show.
const SCOPES: [&str; 2] = ["org:demo/ws:1", "org:demo/ws:2"];

fn provision(dir: &Path) {
    let store = Store::open(dir, Options::default()).unwrap();
    let principal = Principal::parse(ACTOR).unwrap();
    for token in TOKENS {
        let grants: Vec<Grant> = SCOPES
            .into_iter()
            .flat_map(|scope| {
                [Action::Capture, Action::Lookup, Action::Recall].map(|action| (scope, action))
            })
            .map(|(scope, action)| Grant {
                principal: principal.clone(),
                scope: ScopePath::parse(scope).unwrap(),
                action,
                expires_at: None,
                revoked: false,
            })
            .collect();
        store.provision(Uuid::now_v7(), &principal, token, &grants).unwrap();
    }
}

struct Asker {
    http: Client,
    base: String,
}

impl Asker {
    fn new(server: &Server) -> Self {
        Self { http: Client::new(), base: server.base.clone() }
    }

    async fn post(&self, token: &str, path: &str, body: &Value) -> Value {
        let request = self.http.post(format!("{}/v1/{path}", self.base)).bearer_auth(token);
        let reply = request.json(body).send().await.unwrap();
        assert!(reply.status().is_success(), "{path} returned {}", reply.status());
        reply.json().await.unwrap()
    }

    /// The events with this word, once the index is there.
    async fn find(&self, token: &str, scope: &str, word: &str) -> Vec<Value> {
        let query = json!({ "scope": scope, "query": word });
        let answer = self.post(token, "recall", &query).await;
        answer["layers"]["events"].as_array().unwrap().clone()
    }
}

/// A word that all events of a scope have, and no other.
fn marker(tenant: usize, scope: usize) -> String {
    format!("place{tenant}n{scope}x")
}

/// Requires an answer that has something, and nothing from elsewhere.
fn assert_own(answer: &Value, tenant: usize, scope: usize) {
    let events = answer["layers"]["events"].as_array().unwrap();
    assert_ne!(events.as_slice(), [] as [Value; 0]);
    for event in events {
        assert_eq!(event["scope"], SCOPES[scope]);
        assert!(event["text"].as_str().unwrap().contains(&marker(tenant, scope)), "{event}");
    }
}

/// The tenant, the scope, the ID and a word of each event that was acknowledged.
type Stored = Vec<(usize, usize, String, String)>;

/// Asks for what all scopes have, in one scope and in both at once.
async fn assert_separate(asker: &Asker, tenant: usize, scope: usize) {
    let one = json!({ "scope": SCOPES[scope], "query": "shared" });
    assert_own(&asker.post(TOKENS[tenant], "recall", &one).await, tenant, scope);
    let both = json!({ "scopes": SCOPES, "query": "shared" });
    let answers = asker.post(TOKENS[tenant], "recall/batch", &both).await;
    for scope in 0..2 {
        assert_own(&answers["results"][scope], tenant, scope);
    }
}

async fn store(asker: &Asker, tenant: usize, scope: usize, word: String) -> Stored {
    let mut event = body(&word, &format!("shared {word} {}", marker(tenant, scope)));
    event["scope"] = SCOPES[scope].into();
    let reply = asker.post(TOKENS[tenant], "experience?wait=captured", &event).await;
    vec![(tenant, scope, reply["event_id"].as_str().unwrap().to_owned(), word)]
}

async fn work(asker: Arc<Asker>, clients: usize, client: usize) -> Stored {
    let mut stored = Vec::new();
    for round in 0..ROUNDS {
        let (tenant, scope) = (client % 2, round % 2);
        let word = format!("unique{clients}n{client}n{round}");
        stored.extend(store(&asker, tenant, scope, word).await);
        assert_separate(&asker, tenant, scope).await;
    }
    stored
}

/// Waits until the index has an event.
async fn find_once(
    asker: &Asker, (tenant, scope, _, word): &(usize, usize, String, String),
) -> Vec<Value> {
    for _ in 0..200 {
        let found = asker.find(TOKENS[*tenant], SCOPES[*scope], word).await;
        if !found.is_empty() {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    unreachable!("{word} was never found")
}

async fn searchable(asker: &Asker) {
    let query = json!({ "scope": SCOPES[0], "query": "shared" });
    for _ in 0..400 {
        let request = asker.http.post(format!("{}/v1/recall", asker.base)).bearer_auth(TOKENS[0]);
        if request.json(&query).send().await.unwrap().status() == 200 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    unreachable!("the server never became searchable")
}

/// Fills a store by many clients at once, and kills the server right after the last answer.
async fn loaded(dir: &Path) -> Stored {
    provision(dir);
    let server = Server::spawn(command(dir));
    let asker = Arc::new(Asker::new(&server));
    searchable(&asker).await;
    // Without these, the answers during the load could all be empty.
    let mut stored = Stored::new();
    for (tenant, scope) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
        stored.extend(store(&asker, tenant, scope, format!("first{tenant}n{scope}")).await);
    }
    for event in &stored {
        find_once(&asker, event).await;
    }
    for clients in CLIENTS {
        let mut working = JoinSet::new();
        for client in 0..clients {
            working.spawn(work(Arc::clone(&asker), clients, client));
        }
        stored.extend(working.join_all().await.concat());
    }
    drop(server);
    assert_eq!(stored.len(), 4 + ROUNDS * CLIENTS.iter().sum::<usize>());
    stored
}

#[tokio::test(flavor = "multi_thread")]
async fn v05b_02_03_04_answers_under_load_are_right_and_nothing_is_lost() {
    let dir = tempfile::tempdir().unwrap();
    let stored = loaded(dir.path()).await;
    let server = Server::spawn(command(dir.path()));
    let asker = Asker::new(&server);
    searchable(&asker).await;
    for event in &stored {
        let (tenant, scope, id, word) = event;
        let (own, other) = (TOKENS[*tenant], TOKENS[1 - tenant]);
        let path = format!("{}/v1/events/{id}", asker.base);
        for (token, status) in [(own, 200), (other, 404)] {
            let reply = asker.http.get(&path).bearer_auth(token).send().await.unwrap();
            assert_eq!(reply.status(), status);
        }
        // The last ones may still have to be indexed.
        let found = find_once(&asker, event).await;
        assert_eq!(found.len(), 1, "{word}");
        assert_eq!(found[0]["id"], **id);
        assert_eq!(asker.find(other, SCOPES[*scope], word).await, [] as [Value; 0]);
        assert_separate(&asker, *tenant, *scope).await;
    }
}

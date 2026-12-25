//! Short ways to change facts and ask about them.
#![allow(dead_code)] // Not every test file needs all of it.

use anvay_core::{Action, Cardinality, Claim, Correction, ScopePath, Span, Timestamp};
use anvay_storage::{ClaimState, FactChange, FactRequest, Identity, Question, Store};
use serde_json::Value;

use super::{NOW, SCOPE, grant, login, tenant_with_access};

pub const OTHER: &str = "org:demo/ws:b";

pub const fn at(micros: i64) -> Timestamp {
    Timestamp::from_micros(micros)
}

pub const fn span(from: i64, to: i64) -> Span {
    Span { from: at(from), to: Some(at(to)) }
}

pub const ALWAYS: Span = Span { from: at(0), to: None };

pub fn scope(path: &str) -> ScopePath {
    ScopePath::parse(path).unwrap()
}

pub fn decider(store: &Store, token: &str) -> Identity {
    let tenant = tenant_with_access(store, token);
    for action in [Action::Recall, Action::Assert, Action::Decide] {
        store.put_grant(tenant, &grant("agent:one", SCOPE, action)).unwrap();
    }
    login(store, token)
}

pub fn fact(change: FactChange) -> FactRequest {
    FactRequest {
        scope: scope(SCOPE),
        claim: Claim {
            subject: "launch".into(),
            predicate: "budget".into(),
            qualifiers: [].into(),
        },
        change,
        sources: vec![],
        reason: None,
        idempotency_key: None,
    }
}

pub fn record(value: Value, valid: Span) -> FactRequest {
    fact(FactChange::Record { value, valid, verified: true, cardinality: Cardinality::One })
}

pub fn guess(value: Value) -> FactRequest {
    let cardinality = Cardinality::One;
    fact(FactChange::Record { value, valid: ALWAYS, verified: false, cardinality })
}

pub fn correct(value: Option<Value>, valid: Span, based_on: u64) -> FactRequest {
    let correction = Correction { value, valid, replaces: None };
    fact(FactChange::Correct { correction, based_on })
}

pub fn claims(store: &Store, caller: &Identity, valid: i64, known: Option<i64>) -> Vec<ClaimState> {
    let question = Question {
        subject: "launch".into(),
        predicate: None,
        qualifiers: [].into(),
        valid_at: Some(at(valid)),
        known_at: known.map(at),
        limit: 10,
    };
    store.ask(caller, &scope(SCOPE), &question, || NOW).unwrap().claims
}

pub fn values(store: &Store, caller: &Identity, valid: i64, known: Option<i64>) -> Vec<Value> {
    let versions = claims(store, caller, valid, known).into_iter().flat_map(|c| c.versions);
    versions.filter(|version| version.verified).map(|version| version.value).collect()
}

/// The new revision, or 0 for an unverified value.
pub fn send(store: &Store, caller: &Identity, fact: &FactRequest, now: i64) -> u64 {
    store.change_fact(caller, fact, || at(now)).unwrap().revision.unwrap_or(0)
}

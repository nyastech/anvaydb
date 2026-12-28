//! What an export has, and what an import makes of it. See `verification/V12a/cases.md`.
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

#[path = "../../anvay-storage/tests/support/mod.rs"]
mod store;
mod support;

use anvay_core::{Action, CaptureRequest, Decision, Principal, Timestamp};
use anvay_export::{ExportError, Manifest, Wanted, export};
use anvay_storage::{Identity, Options, Store, StoreError, VectorSpace};
use rocksdb::{Direction, IteratorMode};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use store::erasures::{capture, erase, purge, rewrite};
use store::facts::{ALWAYS, at, claims, correct, record, scope, send, span};
use store::reviews::{agent, belief, rejection, send_review, tally, with};
use store::{NOW, SCOPE, database, open, request};
use support::{
    CALLERS, Folders, SECRETS, SUBJECTS, about, answers, contents, exported, fill, give_tokens,
    hex, records, renamed,
};
use uuid::Uuid;

fn lines(bytes: &[u8]) -> Vec<Value> {
    let lines = bytes.split(|byte| *byte == b'\n').filter(|line| !line.is_empty());
    lines.map(|line| serde_json::from_slice(line).unwrap()).collect()
}

#[test]
fn v12a_01_an_export_has_everything_with_its_checksums() {
    let folders = Folders::new();
    let store = Store::open(&folders.at("data"), Options { vectors: true, ..Options::default() });
    let store = store.unwrap();
    let filled = fill(&store);
    let space = VectorSpace { model: "small".into(), version: "2".into(), dimension: 2 };
    let set = store.vector_set(&space).unwrap();
    let done = folders.export(&store);
    let files = contents(&folders.at("export"));
    let manifest = Manifest::read(&folders.at("export")).unwrap();
    assert_eq!((manifest.tenant, manifest.store_id), (filled.agent.tenant(), store.store_id()));
    assert_eq!(manifest.vector_models, [set.space().clone()]);
    let names: Vec<_> = manifest.identities.iter().map(Principal::as_str).collect();
    assert_eq!(names, ["agent:one", "agent:two", "user:asha", "user:lena", "user:omar"]);
    for entry in &manifest.files {
        let bytes = &files[&entry.path];
        let hash = hex(&Sha256::digest(bytes));
        assert_eq!((entry.bytes, &entry.sha256), (bytes.len() as u64, &hash), "{}", entry.path);
        assert_eq!(entry.records, lines(bytes).len() as u64, "{}", entry.path);
        assert!(entry.records > 0, "{} has nothing", entry.path);
    }
    assert_eq!(done.events, filled.events.len() as u64);
    let events = lines(&files["events.jsonl"]);
    for id in &filled.events {
        let event = events.iter().find(|event| event["event_id"] == json!(id)).unwrap();
        let stored = store.event_to_index(filled.agent.tenant(), *id).unwrap().unwrap();
        assert_eq!(event["recorded_at"], stored.recorded_at.as_micros());
        assert_eq!(event["actor"], stored.actor.as_str());
        assert_eq!(event["request"], serde_json::to_value(&stored.request).unwrap());
    }
    // The first value of the launch, what was left of it, and all that came later.
    let launch = lines(&files["claims.jsonl"]);
    let launch = launch.iter().find(|claim| claim["claim"]["subject"] == "launch").unwrap();
    let versions = lines(&files["versions.jsonl"]);
    let of_launch = versions.iter().filter(|version| version["claim_id"] == launch["claim_id"]);
    assert!(of_launch.clone().any(|version| version["place"].get("closed").is_some()));
    assert_eq!(of_launch.count(), 7);
}

/// Imports to a new folder, and returns the store with its callers.
fn imported(folders: &Folders, name: &str) -> (Store, [Identity; 2]) {
    let done = folders.import(name).unwrap();
    let store = open(&folders.at(name));
    assert_eq!(store.store_id(), done.store_id);
    let callers = give_tokens(&store, done.tenant, CALLERS);
    (store, callers)
}

#[test]
fn v12a_02_an_imported_store_answers_the_same() {
    let (folders, source, filled) = exported();
    let (store, callers) = imported(&folders, "new");
    let of_source = [filled.agent.clone(), filled.person.clone()];
    let expected = answers(&source, &of_source, &SUBJECTS);
    assert_eq!(answers(&store, &callers, &SUBJECTS), expected);
    assert!(expected.contains("7.25") && expected.contains("user:omar"));
    assert_ne!(source.store_id(), store.store_id());
    let tenant = filled.agent.tenant();
    let (before, after) = (source.record_counts(tenant), store.record_counts(tenant));
    assert_eq!(before.unwrap(), after.unwrap());
    // Erasures are told the same, only that this one has nothing left to do.
    for id in erase(&source, &filled.agent, &filled.erased).erasures {
        let [before, after] = [(&source, &filled.agent), (&store, &callers[0])]
            .map(|(store, caller)| store.erasure(caller, id, || NOW).unwrap().unwrap());
        assert_eq!((&before.scope, &before.actor), (&after.scope, &after.actor));
        assert_eq!((before.requested_at, before.events()), (after.requested_at, after.events()));
    }
    assert_eq!(store.unfinished_erasures().unwrap(), []);
}

#[test]
fn v12a_02_a_repeated_request_is_recognized() {
    let (folders, source, filled) = exported();
    let (store, [agent, person]) = imported(&folders, "new");
    let newest = store.newest_change(agent.tenant()).unwrap();
    assert_eq!(newest, source.newest_change(agent.tenant()).unwrap());
    let again = CaptureRequest {
        labels: vec!["run:7".into()],
        idempotency_key: Some("the first".into()),
        ..request("the first")
    };
    let done = store.capture(&agent, &again, || NOW).unwrap();
    assert_eq!((done.event_id, done.replayed), (filled.events[0], true));
    let other = CaptureRequest { observed_at: at(7), ..again };
    let refused = store.capture(&agent, &other, || NOW);
    assert!(matches!(refused, Err(StoreError::PayloadMismatch { .. })));
    let fact = about("launch", &filled.events[..2], record(json!(5), span(0, 100)));
    let done = store.change_fact(&agent, &fact, || NOW).unwrap();
    assert_eq!((done.replayed, done.recorded_at), (true, at(2_000)));
    assert!(matches!(store.capture(&person, &other, || NOW), Err(StoreError::Denied)));
    assert_eq!(store.newest_change(agent.tenant()).unwrap(), newest);
}

fn assert_no_secret(folders: &Folders) {
    for (name, bytes) in contents(&folders.at("export")) {
        for secret in SECRETS {
            // A key that a client chose stays, so that it is not used again.
            let text = String::from_utf8(bytes.clone()).unwrap();
            let mut found = text.lines().filter(|line| line.contains(secret));
            let is_key = |line: &str| {
                let mut line: Value = serde_json::from_str(line).unwrap();
                name.ends_with("_keys.jsonl")
                    && line["request"].is_null()
                    && line["key"].take().as_str().unwrap().contains(secret)
                    && !line.to_string().contains(secret)
            };
            assert!(found.all(is_key), "{name} has {secret}");
        }
    }
}

#[test]
fn v12a_03_nothing_erased_is_exported_or_comes_back() {
    let (folders, source, filled) = exported();
    assert_no_secret(&folders);
    // What was only hidden is purged now, and the rest of the erasure goes on.
    assert_eq!(source.unfinished_erasures().unwrap().len(), 2);
    let (store, [agent, _]) = imported(&folders, "new");
    let newest = store.newest_change(agent.tenant()).unwrap();
    for id in &filled.erased {
        assert!(store.event(&agent, *id, || NOW).unwrap().is_none());
    }
    for word in SECRETS {
        let again = CaptureRequest {
            labels: vec!["run:7".into()],
            idempotency_key: Some(word.into()),
            ..request(word)
        };
        let refused = store.capture(&agent, &again, || NOW);
        assert!(matches!(refused, Err(StoreError::Erased)), "{word}");
    }
    let secret = record(json!(format!("only {}", SECRETS[2])), span(0, 100));
    let fact = about("gone", &[filled.erased[2]], secret);
    let refused = store.change_fact(&agent, &fact, || NOW);
    assert!(matches!(refused, Err(StoreError::Erased)));
    // The vote that the erased decision had replaced does not count again.
    assert_eq!(tally(&store, &agent, &rejection()), (0, 2));
    // Nothing of it all has changed anything.
    assert_eq!(store.newest_change(agent.tenant()).unwrap(), newest);
    // Once the erasure has ended, the export is the same.
    while !source.unfinished_erasures().unwrap().is_empty() {
        assert!(rewrite(&source).unwrap());
        source.complete_erasures(&source.unfinished_erasures().unwrap(), || NOW).unwrap();
    }
    export(&source, None, &folders.at("later"), NOW).unwrap();
    let [before, after] = ["export", "later"].map(|name| records(&folders.at(name)));
    for (name, bytes) in &before {
        assert!(name == "erasures.jsonl" || *bytes == after[name], "{name}");
    }
}

#[test]
fn v12a_08_identities_can_get_other_names() {
    let (folders, source, filled) = exported();
    let names = [("user:asha", "user:asha.rao"), ("agent:one", "agent:first")];
    let tenant = Uuid::now_v7();
    let identities = renamed(&names);
    let wanted = Wanted { tenant: Some(tenant), identities, ..Wanted::default() };
    assert_eq!(folders.import_as("new", wanted).unwrap().tenant, tenant);
    let store = open(&folders.at("new"));
    let callers = give_tokens(&store, tenant, ["agent:first", "user:lena"]);
    let of_source = [filled.agent, filled.person];
    let rename = |text: String| {
        let text = text.replace("agent:one", "agent:first");
        text.replace(&format!("Principal(\"{}\")", names[0].0), "Principal(\"user:asha.rao\")")
    };
    // Contents still have the old name, as evidence.
    let expected = rename(answers(&source, &of_source, &SUBJECTS));
    assert_eq!(answers(&store, &callers, &SUBJECTS), expected);
    assert!(expected.contains("String(\"user:asha\")"));
    // A new review under the new name takes the place of the old one.
    let changed = json!({
        "reviewer": "user:asha.rao", "decision": "approve", "decided_at": "2026-03-01T00:00:00Z",
    });
    send_review(&store, &callers[0], &with(rejection(), changed));
    assert_eq!(tally(&store, &callers[0], &rejection()), (1, 1));
    // The new names also stay in a further export.
    drop(callers);
    export(&store, None, &folders.at("second"), NOW).unwrap();
    let second = Manifest::read(&folders.at("second")).unwrap();
    assert!(second.identities.iter().all(|name| name.as_str() != "user:asha"));
}

#[test]
fn v12a_08_names_that_would_change_the_meaning_are_refused() {
    let (folders, _, _) = exported();
    let refused = |names: &[(&str, &str)], why: &str| {
        let wanted = Wanted { identities: renamed(names), ..Wanted::default() };
        let error = folders.import_as("new", wanted).unwrap_err();
        assert!(matches!(&error, ExportError::Refused(_)), "{error}");
        assert!(error.to_string().contains(why), "{error}");
        assert!(!folders.at("new").exists());
    };
    refused(&[("user:asha", "user:omar")], "two identities would become user:omar");
    refused(&[("user:asha", "user:x"), ("user:omar", "user:x")], "two identities");
    refused(&[("user:asha", "agent:asha")], "another kind");
    refused(&[("user:ashna", "user:asha.rao")], "does not name user:ashna");
    let swapped = renamed(&[("user:asha", "user:omar"), ("user:omar", "user:asha")]);
    folders.import_as("new", Wanted { identities: swapped, ..Wanted::default() }).unwrap();
    let twice = br#"{ "user:asha": "user:a", "user:asha": "user:b" }"#;
    assert!(anvay_export::Identities::parse(twice).is_err());
}

#[test]
fn v12a_10_an_export_has_no_credentials() {
    let (folders, _, _) = exported();
    for token in ["agent", "lena"] {
        let hash = Sha256::digest(token);
        let hex = hex(&hash);
        let numbers = serde_json::to_string(hash.as_slice()).unwrap();
        for (name, bytes) in contents(&folders.at("export")) {
            let text = String::from_utf8(bytes).unwrap();
            assert!(!text.contains(&hex) && !text.contains(&numbers), "{name}");
        }
    }
    let done = folders.import("new").unwrap();
    let store = open(&folders.at("new"));
    for token in ["agent", "lena"] {
        assert!(matches!(store.authenticate(token, NOW), Err(StoreError::Denied)));
    }
    let [one, two] = give_tokens(&store, done.tenant, ["agent:one", "agent:two"]);
    let may = |caller, path, action, now| {
        store.check_access(caller, &scope(path), action, || Timestamp::from_micros(now)).is_ok()
    };
    assert!(may(&one, SCOPE, Action::Recall, 1_000));
    assert!(!may(&one, "org:demo", Action::Capture, 1_000));
    assert!(may(&two, SCOPE, Action::Recall, 0) && !may(&two, SCOPE, Action::Recall, 1));
}

#[test]
fn v12a_13_an_imported_store_goes_on() {
    let (folders, _, filled) = exported();
    let (store, callers) = imported(&folders, "new");
    let [agent, person] = &callers;
    // A store without a change since has the same export.
    export(&store, None, &folders.at("second"), NOW).unwrap();
    assert_eq!(records(&folders.at("second")), records(&folders.at("export")));
    let event = capture(&store, agent, "a new one");
    assert!(!filled.events.contains(&event));
    let revision = claims(&store, agent, 10, None)[0].revision;
    let fact = about("launch", &[event], correct(Some(json!(9)), span(0, 10), revision));
    assert_eq!(send(&store, agent, &fact, 8_000), revision + 1);
    // Correcting it does not bring back what it had been before.
    let gone = about("gone", &[event], record(json!("anew"), ALWAYS));
    assert!(send(&store, agent, &gone, 8_000) > 1);
    let approval = json!({ "reviewer": "user:noor", "decision": "approve" });
    send_review(&store, agent, &with(rejection(), approval));
    assert_eq!(tally(&store, agent, &rejection()), (1, 2));
    // Once no review is left behind it, the policy goes too.
    let mut reviews = belief(&store, agent, &rejection()).unwrap();
    reviews.votes.retain(|vote| vote.decision == Decision::Reject);
    let behind: Vec<_> = reviews.votes.iter().map(|vote| vote.event_id).collect();
    let policy = *filled.events.last().unwrap();
    assert!(store.event(person, policy, || NOW).unwrap().is_some());
    erase(&store, agent, &behind);
    assert!(store.event(person, policy, || NOW).unwrap().is_none());
    erase(&store, agent, &filled.events[..3]);
    purge(&store);
    let left = claims(&store, agent, 75, None).remove(0).versions;
    let left: Vec<_> = left.into_iter().map(|version| version.value).collect();
    assert_eq!(left, [json!("perhaps")]);
    let expected = answers(&store, &callers, &SUBJECTS);
    drop(store);
    assert_eq!(answers(&open(&folders.at("new")), &callers, &SUBJECTS), expected);
}

#[test]
fn v12a_08_an_erased_decision_stays_replaced_after_a_rename() {
    let folders = Folders::new();
    let source = open(&folders.at("data"));
    let caller = agent(&source);
    let review = |changes| with(with(rejection(), json!({ "reviewer": "user:omar" })), changes);
    send_review(&source, &caller, &review(json!({ "id": "r2" })));
    let changed = json!({
        "id": "r2", "decision": "approve", "decided_at": "2026-02-01T00:00:00Z",
    });
    let changed = send_review(&source, &caller, &review(changed));
    folders.export(&source);
    let identities = renamed(&[("user:omar", "user:omar.k")]);
    let wanted = Wanted { identities, ..Wanted::default() };
    let tenant = folders.import_as("new", wanted).unwrap().tenant;
    // Only the event and the place of its vote tell whom the damaged one was for.
    let db = database(&folders.at("new"));
    let beliefs = db.cf_handle("beliefs").unwrap();
    let mode = IteratorMode::From(&[33], Direction::Forward);
    let mut votes = db.iterator_cf(beliefs, mode).map(|entry| entry.unwrap().0);
    let vote = votes.find(|key| key[0] == 33 && key.ends_with(changed.as_bytes())).unwrap();
    drop(votes);
    db.put_cf(beliefs, vote, b"\x01{").unwrap();
    drop(db);
    let store = open(&folders.at("new"));
    let [caller, _] = give_tokens(&store, tenant, CALLERS);
    erase(&store, &caller, &[changed]);
    purge(&store);
    assert_eq!(tally(&store, &caller, &rejection()), (0, 0));
}

//! Exports that somebody changed, checksums included. See `verification/V12a/cases.md`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

#[path = "../../anvay-storage/tests/support/mod.rs"]
mod store;
mod support;

use std::fmt::Write;
use std::fs;

use anvay_core::{Action, CaptureRequest};
use anvay_export::ExportError;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use store::facts::scope;
use store::reviews::POLICIES;
use store::{NOW, grant, open, request};
use support::{Folders, assert_isolated, exported, hex};

/// Changes one file, with its checksums made to fit, as only a program would.
fn forge(folders: &Folders, name: &str, change: impl FnOnce(&mut Vec<Value>)) {
    let at = |name: &str| folders.at("export").join(name);
    let text = fs::read_to_string(at(name)).unwrap();
    let mut lines: Vec<Value> =
        text.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    change(&mut lines);
    let mut text = String::new();
    for line in &lines {
        writeln!(text, "{line}").unwrap();
    }
    fs::write(at(name), &text).unwrap();
    let mut manifest: Value =
        serde_json::from_slice(&fs::read(at("manifest.json")).unwrap()).unwrap();
    for entry in manifest["files"].as_array_mut().unwrap() {
        if entry["path"] == name {
            entry["records"] = lines.len().into();
            entry["bytes"] = text.len().into();
            entry["sha256"] = hex(&Sha256::digest(&text)).into();
        }
    }
    seal(folders, &manifest);
}

fn seal(folders: &Folders, manifest: &Value) {
    let manifest = manifest.to_string();
    let sum = format!("{}  manifest.json\n", hex(&Sha256::digest(&manifest)));
    fs::write(folders.at("export").join("manifest.json"), manifest).unwrap();
    fs::write(folders.at("export").join("manifest.sha256"), sum).unwrap();
}

/// A name, a file, and what somebody does to its lines.
type Forgery = (&'static str, &'static str, fn(&mut Vec<Value>));

const FORGERIES: [Forgery; 34] = [
    ("a replaced event that never was", "changes.jsonl", |lines| {
        lines[0]["change"] = json!({ "replace": lines[0]["change"]["insert"] });
    }),
    ("an event that was stored twice", "changes.jsonl", |lines| {
        let mut again = lines[0].clone();
        again["sequence"] = (lines.len() + 1).into();
        lines.push(again);
    }),
    ("a replacement that is not there", "changes.jsonl", |lines| {
        let event_id = lines[0]["change"]["insert"].clone();
        let mut more = lines[0].clone();
        more["sequence"] = (lines.len() + 1).into();
        more["change"] = json!({ "replace": event_id });
        lines.push(more);
    }),
    ("a key of a fact without its request", "fact_keys.jsonl", |lines| {
        let line = lines.iter_mut().find(|line| !line["request"].is_null()).unwrap();
        line["request"] = Value::Null;
    }),
    ("a version from before its fact", "versions.jsonl", |lines| {
        lines[0]["version"]["recorded"]["from"] = 1.into();
    }),
    ("a second key of an event", "event_keys.jsonl", |lines| {
        let mut more = lines.iter().find(|line| !line["request"].is_null()).unwrap().clone();
        more["key"] = "another".into();
        lines.push(more);
    }),
    ("a gap in the log", "changes.jsonl", |lines| drop(lines.remove(1))),
    ("an event twice", "events.jsonl", |lines| lines.push(lines[0].clone())),
    ("another number", "events.jsonl", |lines| lines[0]["sequence"] = 2.into()),
    ("no content", "events.jsonl", |lines| lines[0]["request"]["content"]["text"] = "".into()),
    ("no vote", "events.jsonl", |lines| {
        for line in lines {
            line["vote"] = Value::Null;
        }
    }),
    ("a new field", "events.jsonl", |lines| lines[0]["more"] = 1.into()),
    ("an unknown actor", "events.jsonl", |lines| lines[0]["actor"] = "user:new".into()),
    ("a missing event", "events.jsonl", |lines| drop(lines.remove(0))),
    ("another subject", "claims.jsonl", |lines| lines[0]["claim"]["subject"] = "x".into()),
    ("a missing claim", "claims.jsonl", |lines| drop(lines.remove(0))),
    ("an endless one", "versions.jsonl", |lines| {
        lines.last_mut().unwrap()["version"]["recorded"]["to"] = Value::Null;
    }),
    ("another subject", "beliefs.jsonl", |lines| lines[0]["subject"] = "x".into()),
    ("an unknown review", "policies.jsonl", |lines| {
        lines[0]["reviews"][0] = json!("01a2b7f7-92c8-700f-9c7e-7787c82a0843");
    }),
    ("the key of another request", "event_keys.jsonl", |lines| {
        for line in lines {
            line["request"] = "00".repeat(32).into();
        }
    }),
    ("the key of another caller", "event_keys.jsonl", |lines| {
        for line in lines {
            line["actor"] = "user:lena".into();
        }
    }),
    ("the hash of an erased event", "event_keys.jsonl", |lines| {
        let erased = lines.iter_mut().find(|line| line["request"].is_null()).unwrap();
        erased["request"] = "00".repeat(32).into();
    }),
    ("a change of no fact", "fact_keys.jsonl", |lines| {
        lines[0]["claim_id"] = json!("01a2b7f7-92c8-700f-9c7e-7787c82a0843");
    }),
    ("a revision that never was", "fact_keys.jsonl", |lines| {
        let one = lines.iter_mut().find(|line| !line["revision"].is_null()).unwrap();
        one["revision"] = 99.into();
    }),
    ("an erasure of nothing", "erasures.jsonl", |lines| {
        lines[0]["last_change"] = (lines[0]["first_change"].as_u64().unwrap() - 1).into();
    }),
    ("an erasure of more", "erasures.jsonl", |lines| lines[0]["first_change"] = 1.into()),
    ("a policy without reviews", "policies.jsonl", |lines| lines[0]["reviews"] = json!([])),
    // The approval itself, which is an event but no review.
    ("a policy of another event", "policies.jsonl", |lines| {
        lines[0]["reviews"][0] = lines[0]["event_id"].clone();
    }),
    ("too many revisions", "claims.jsonl", |lines| lines[0]["revision"] = u64::MAX.into()),
    ("too many revisions", "forgotten.jsonl", |lines| lines[0]["revision"] = u64::MAX.into()),
    ("claims without a version", "versions.jsonl", Vec::clear),
    ("votes without a belief", "beliefs.jsonl", Vec::clear),
    ("a removed event that is there", "changes.jsonl", |lines| {
        let event = lines[0]["change"]["insert"]["event_id"].clone();
        let claim = lines.iter_mut().rev().find(|line| !line["change"]["remove"].is_null());
        claim.unwrap()["change"] = json!({ "remove": { "event_id": event } });
    }),
    ("no first change", "erasures.jsonl", |lines| lines[0]["first_change"] = 0.into()),
];

#[test]
fn v12a_04_records_that_do_not_fit_are_refused() {
    for (what, name, change) in FORGERIES {
        let (folders, _, _) = exported();
        forge(&folders, name, change);
        let error = folders.import("new").expect_err(what);
        assert!(!matches!(error, ExportError::Refused(_)), "{what}: {error}");
        assert_isolated(&folders);
        // The right one can go to the same folder.
        fs::remove_dir_all(folders.at("export")).unwrap();
        folders.export(&open(&folders.at("data")));
        folders.import("new").unwrap();
    }
}

/// What an import says of a forged export.
fn refusal(folders: &Folders) -> String {
    let error = folders.import("new").unwrap_err();
    assert_isolated(folders);
    error.to_string()
}

#[test]
fn v12a_04_the_log_has_each_event_once() {
    let (folders, _, _) = exported();
    let mut last = 0;
    // The second event is stored again instead of the first, so that the numbers add up.
    forge(&folders, "changes.jsonl", |lines| {
        last = lines.len() + 1;
        let mut again = lines[1].clone();
        again["sequence"] = last.into();
        lines.push(again);
        lines[0]["change"] = json!({ "replace": lines[0]["change"]["insert"] });
    });
    forge(&folders, "events.jsonl", |lines| {
        let second = lines.iter_mut().find(|line| line["sequence"] == 2).unwrap();
        second["sequence"] = last.into();
    });
    let said = refusal(&folders);
    assert!(said.contains("the log has another change there"), "{said}");
}

#[test]
fn v12a_04_a_policy_needs_its_own_approval() {
    let (folders, store, filled) = exported();
    let access = grant("user:lena", POLICIES, Action::Capture);
    store.put_grant(filled.person.tenant(), &access).unwrap();
    let request = CaptureRequest { scope: scope(POLICIES), ..request("something else") };
    let other = store.capture(&filled.person, &request, || NOW).unwrap().event_id;
    fs::remove_dir_all(folders.at("export")).unwrap();
    folders.export(&store);
    forge(&folders, "policies.jsonl", |lines| {
        lines[0]["promoted"]["event_id"] = json!(other);
        lines[0]["event_id"] = json!(other);
    });
    let said = refusal(&folders);
    assert!(said.contains("the log has another change there"), "{said}");
}

//! Runs the tests of the Python migration tools, and a whole move to a real server.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod support;

use std::path::Path;
use std::process::Command;

use anvay_core::{Action, Grant, Principal, ScopePath};
use anvay_storage::{Options, Store};
use serde_json::{Value, json};
use support::{ACTOR, SCOPE, write_metrics};
use uuid::Uuid;

fn python(words: &[&str]) -> Command {
    let sdk = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sdk/python");
    let mut command = Command::new("python3");
    command.arg("-B").args(words).current_dir(sdk.join("tests")).env("PYTHONPATH", sdk.join("src"));
    command
}

#[test]
fn v13b_01_02_03_04_05_06_07_08_09_10_11_12_13_14_the_outbox_keeps_two_services_alike() {
    let output = python(&["-m", "unittest", "-v", "test_migration", "test_migration_order"])
        .output()
        .unwrap();
    let report = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{report}");
    assert!(report.contains("Ran 93 tests") && !report.contains("skipped="), "{report}");
}

fn tenant(store: &Store, token: &str) -> String {
    let (id, principal) = (Uuid::now_v7(), Principal::parse(ACTOR).unwrap());
    store.provision(id, &principal, token, &[]).unwrap();
    for action in [Action::Capture, Action::Lookup, Action::Recall, Action::Erase] {
        let scope = ScopePath::parse(SCOPE).unwrap();
        let grant =
            Grant { principal: principal.clone(), scope, action, expires_at: None, revoked: false };
        store.put_grant(id, &grant).unwrap();
    }
    id.to_string()
}

/// Runs the whole move with a store in `dir`, and returns its report.
fn moved(dir: &Path) -> Value {
    let (data, report) = (dir.join("store"), dir.join("report.json"));
    let store = Store::open(&data, Options::default()).unwrap();
    let tokens = ["0123456789abcdef0123456789abcdef", "fedcba9876543210fedcba9876543210"];
    let tenants: Value = tokens.iter().map(|token| (tenant(&store, token), *token)).collect();
    drop(store);
    let output = python(&["move_to_anvaydb.py"])
        .env("ANVAY_SERVER", env!("CARGO_BIN_EXE_anvaydb"))
        .env("ANVAY_TENANTS", tenants.to_string())
        .envs([("ANVAY_DATA", &data), ("ANVAY_REPORT", &report)])
        .env("ANVAY_SCOPE", SCOPE)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    serde_json::from_slice(&std::fs::read(report).unwrap()).unwrap()
}

#[test]
fn v13b_15_16_a_move_loses_nothing_while_both_services_fail() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let report = moved(dir.path());
    let rows = report["tenants"].as_array().unwrap();
    let sum = |name: &str| rows.iter().map(|row| row[name].as_u64().unwrap()).sum::<u64>();
    let checks = ["switched", "went_back", "early_refused", "checks_clean"];
    let failed = rows.iter().flat_map(|row| checks.map(|name| &row[name]));
    let failed = failed.filter(|held| **held != json!(true)).count();
    let faults = report["faults"].as_object().unwrap();
    let metrics = json!({
        "move_tenants": rows.len(),
        "move_events": sum("kept"),
        "move_erased": sum("erased"),
        "move_faults": faults.values().map(|count| count.as_u64().unwrap()).sum::<u64>(),
        "move_comparisons": sum("compared"),
        "move_hits": sum("hits"),
        "move_lost": sum("lost"),
        "move_extra": sum("extra") + sum("twice"),
        "move_unauthorized": sum("unauthorized"),
        "move_unexplained": sum("unknown") + sum("dropped"),
        "move_failed_checks": failed,
    });
    let written = json!({ "metrics": metrics, "moves": rows, "move_faults": faults });
    write_metrics(dir.path(), "v13b-metrics.json", &written);
    for name in
        ["move_lost", "move_extra", "move_unauthorized", "move_unexplained", "move_failed_checks"]
    {
        assert_eq!(metrics[name], 0, "{written}");
    }
}

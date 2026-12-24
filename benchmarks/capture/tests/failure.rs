#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::process::Command;

use serde_json::{Value, json};

#[test]
fn a_failed_run_still_writes_a_report_and_exits_with_an_error() {
    let work_dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("failed-bench");
    let output = Command::new(env!("CARGO_BIN_EXE_capture-bench"))
        .args(["--server", "/bin/false", "--work-dir"])
        .arg(work_dir)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["error"], "server did not start");
    assert_eq!(report["results"], json!([]));
    assert_eq!(report["metrics"]["sweep_measurements"], 0);
}

//! Runs the Python SDK's own tests against a real server.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod support;

use std::path::Path;
use std::process::Command;

use support::{SCOPE, Server, TOKEN};

#[test]
fn v09a_12_and_v09b_10_and_v07_20_and_v10a_20_the_python_sdk_tells_results_and_errors_apart() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path());
    let sdk = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sdk/python");
    let output = Command::new("python3")
        .args(["-B", "-m", "unittest", "-v", "test_client"])
        .current_dir(sdk.join("tests"))
        .env("PYTHONPATH", sdk.join("src"))
        .envs([("ANVAY_URL", server.base.as_str()), ("ANVAY_TOKEN", TOKEN), ("ANVAY_SCOPE", SCOPE)])
        .output()
        .unwrap();
    let report = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{report}");
    assert!(report.contains("Ran 17 tests") && !report.contains("skipped"), "{report}");
}

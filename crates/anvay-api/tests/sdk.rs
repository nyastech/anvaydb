//! Runs the Python SDK's own tests against a real server.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

#[path = "support/model.rs"]
mod model;
mod support;

use std::path::Path;
use std::process::Command;

use model::Model;
use support::{PERSON_TOKEN, POLICIES, SCOPE, Server, TOKEN, command, provision_person};

#[tokio::test(flavor = "multi_thread")]
async fn v09a_12_v09b_10_v07_20_v10a_20_v08a_23_and_v08b_13_the_python_sdk_tells_results_and_errors_apart()
 {
    let dir = tempfile::tempdir().unwrap();
    provision_person(dir.path());
    let mut command = command(dir.path());
    Model::start().await.configure(&mut command);
    let server = Server::spawn(command);
    let sdk = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sdk/python");
    let output = Command::new("python3")
        .args(["-B", "-m", "unittest", "-v", "test_client"])
        .current_dir(sdk.join("tests"))
        .env("PYTHONPATH", sdk.join("src"))
        .envs([("ANVAY_URL", server.base.as_str()), ("ANVAY_TOKEN", TOKEN), ("ANVAY_SCOPE", SCOPE)])
        .envs([("ANVAY_PERSON_TOKEN", PERSON_TOKEN), ("ANVAY_POLICIES", POLICIES)])
        .output()
        .unwrap();
    let report = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{report}");
    assert!(report.contains("Ran 19 tests") && !report.contains("skipped"), "{report}");
}

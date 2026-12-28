//! Exports and imports with the real program. See `verification/V12a/cases.md`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use serde_json::{Value, json};
use support::{SCOPE, Server, TOKEN, body, capture, command, event_id, lookup};

const NEW_TOKEN: &str = "00112233445566778899aabbccddeeff";

struct Folders(tempfile::TempDir);

impl Folders {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn at(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    /// A server with the new token.
    fn serve(&self, name: &str) -> Command {
        let mut command = command(&self.at(name));
        command.args(["--profile", "demo"]).env("ANVAY_DEMO_TOKEN", NEW_TOKEN);
        command.stderr(Stdio::piped());
        command
    }

    fn export(&self) -> Command {
        let mut command = tool("export", &self.at("data"));
        command.arg("--to").arg(self.at("export"));
        command
    }

    fn import(&self, name: &str) -> Command {
        let mut command = tool("import", &self.at(name));
        command.arg("--from").arg(self.at("export"));
        command
    }
}

fn tool(name: &str, data: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_anvaydb"));
    command.arg(name).arg("--data-dir").arg(data).stdin(Stdio::null());
    command
}

fn run(mut command: Command) -> Output {
    let done = command.output().unwrap();
    assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
    done
}

fn refused(mut command: Command, why: &str) {
    let done = command.output().unwrap();
    let said = String::from_utf8(done.stderr).unwrap();
    assert!(!done.status.success() && said.contains(why), "{said}");
}

/// Kills it after this time. Returns whether it had ended well by itself.
fn run_for(mut command: Command, time: Duration) -> bool {
    let mut child = command.stdout(Stdio::null()).spawn().unwrap();
    std::thread::sleep(time);
    let ended = child.try_wait().unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(ended.is_none_or(|status| status.success()), "{command:?}");
    ended.is_some()
}

fn with_token(data: &Path, token: &str) -> Server {
    let mut command = command(data);
    command.args(["--profile", "demo"]).env("ANVAY_DEMO_TOKEN", token);
    Server::spawn(command)
}

async fn found(server: &Server, token: &str) -> Value {
    let query =
        json!({ "scope": SCOPE, "query": "directory listing", "include": ["events", "facts"] });
    let request = reqwest::Client::new().post(format!("{}/v1/recall", server.base));
    // The index is built after the start.
    for _ in 0..200 {
        let reply = request.try_clone().unwrap().bearer_auth(token).json(&query).send().await;
        let reply = reply.unwrap();
        if reply.status() == 200 {
            let layers = reply.json::<Value>().await.unwrap()["layers"].take();
            let count = |layer: &str| layers[layer].as_array().map_or(0, Vec::len);
            // The fact came last, so the index may have the events before it.
            if (count("events"), count("facts")) == (2, 1) {
                return layers;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    unreachable!("the search never found all three")
}

async fn seen(server: &Server, token: &str, event: &str) -> (u16, String) {
    let reply = lookup(&server.base, token, event).await;
    (reply.status().as_u16(), reply.text().await.unwrap())
}

/// Two events and a fact. Returns the events.
async fn filled(folders: &Folders) -> (Server, [String; 2]) {
    let server = Server::start(&folders.at("data"));
    let mut events = Vec::new();
    for (key, text) in [("1", "Rejected a directory listing"), ("2", "Another directory listing")] {
        events.push(event_id(capture(&server.base, TOKEN, &body(key, text)).await).await);
    }
    let fact = json!({
        "scope": SCOPE, "subject": "directory listing", "predicate": "use", "value": "no",
        "verified": true, "valid": { "from": "2026-01-01T00:00:00Z" }, "sources": [events[0]],
    });
    let request = reqwest::Client::new().post(format!("{}/v1/facts", server.base));
    let reply = request.bearer_auth(TOKEN).json(&fact).send().await.unwrap();
    assert!(reply.status().is_success(), "{}", reply.text().await.unwrap());
    (server, events.try_into().unwrap())
}

#[tokio::test]
async fn v12a_12_another_server_finds_the_same() {
    let folders = Folders::new();
    let (server, events) = filled(&folders).await;
    let before = found(&server, TOKEN).await;
    assert_ne!(before["facts"], json!([]));
    let kept = [seen(&server, TOKEN, &events[0]).await, seen(&server, TOKEN, &events[1]).await];
    // It still runs, so nothing else may use its folder.
    refused(folders.export(), "another process owns the data directory");
    assert!(!folders.at("export").exists());
    drop(server);
    let mut inside = tool("export", &folders.at("data"));
    inside.arg("--to").arg(folders.at("data/export"));
    refused(inside, "in the data directory");
    run(folders.export());
    let said = String::from_utf8(run(folders.import("new")).stdout).unwrap();
    assert!(said.contains("2 events"), "{said}");
    let server = with_token(&folders.at("new"), NEW_TOKEN);
    assert_eq!(seen(&server, TOKEN, &events[0]).await.0, 401);
    for (event, kept) in events.iter().zip(&kept) {
        assert_eq!(seen(&server, NEW_TOKEN, event).await, *kept);
    }
    assert_eq!(found(&server, NEW_TOKEN).await, before);
    let again = capture(&server.base, NEW_TOKEN, &body("1", "Rejected a directory listing")).await;
    let again: Value = again.json().await.unwrap();
    assert_eq!((&again["event_id"], &again["replayed"]), (&json!(events[0]), &json!(true)));
}

#[tokio::test]
async fn v12a_08_the_program_takes_other_names_from_a_file() {
    let folders = Folders::new();
    let (server, events) = filled(&folders).await;
    drop(server);
    run(folders.export());
    let manifest: Value =
        serde_json::from_slice(&fs::read(folders.at("export/manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["identities"], json!(["agent:prospector"]));
    fs::write(folders.at("names"), r#"{ "agent:prospector": "user:prospector" }"#).unwrap();
    let with_names = || {
        let mut import = folders.import("new");
        import.arg("--identities").arg(folders.at("names"));
        import
    };
    refused(with_names(), "another kind");
    fs::write(folders.at("names"), r#"{ "agent:prospector": "agent:scout" }"#).unwrap();
    run(with_names());
    // The demo caller now is somebody else, who gets access of their own.
    let server = with_token(&folders.at("new"), NEW_TOKEN);
    let (status, event) = seen(&server, NEW_TOKEN, &events[0]).await;
    assert!(status == 200 && event.contains("agent:scout"), "{event}");
}

#[tokio::test]
async fn v12a_06_an_import_can_be_killed_at_any_moment() {
    let folders = Folders::new();
    let (server, events) = filled(&folders).await;
    drop(server);
    // Before the import has made its folder, there is nothing that a server could open.
    let (mut cut, mut time) = (0, Duration::ZERO);
    run(folders.export());
    while !run_for(folders.import("new"), time) {
        let is_begun =
            ["ISOLATED", "ISOLATED.tmp"].iter().any(|name| folders.at("new").join(name).exists());
        if is_begun {
            refused(folders.serve("new"), "not completely restored or imported");
            cut += 1;
        } else if folders.at("new/FORMAT").exists() {
            // It was killed after its end.
            break;
        }
        time += Duration::from_millis(3);
    }
    assert!(cut > 0, "{cut}");
    let server = with_token(&folders.at("new"), NEW_TOKEN);
    assert_eq!(seen(&server, NEW_TOKEN, &events[0]).await.0, 200);
}

#[tokio::test]
async fn v12a_07_an_export_can_be_killed_at_any_moment() {
    let folders = Folders::new();
    let (server, events) = filled(&folders).await;
    drop(server);
    let mut cut = 0;
    // Once each of its files has appeared. How long it takes to get there differs too much.
    for name in ["grants", "events", "versions", "policies", "manifest"] {
        for _ in 0..5 {
            let file = folders.at("export").join(name);
            let files = ["jsonl", "sha256"].map(|kind| file.with_extension(kind));
            let mut export = folders.export().stdout(Stdio::null()).spawn().unwrap();
            while !files.iter().any(|file| file.exists()) && export.try_wait().unwrap().is_none() {}
            export.kill().unwrap();
            export.wait().unwrap();
            if folders.import("early").output().unwrap().status.success() {
                // It was killed after its end.
                fs::remove_dir_all(folders.at("early")).unwrap();
            } else {
                assert!(!folders.at("early").exists());
                cut += 1;
            }
            fs::remove_dir_all(folders.at("export")).unwrap();
        }
    }
    assert!(cut > 0, "{cut}");
    run(folders.export());
    run(folders.import("new"));
    for name in ["new", "data"] {
        let server = with_token(&folders.at(name), NEW_TOKEN);
        assert_eq!(seen(&server, NEW_TOKEN, &events[0]).await.0, 200);
    }
}

/// Returns once nothing of the event is left.
async fn erase(server: &Server, event: &str) {
    let client = reqwest::Client::new();
    let erase = json!({ "scope": SCOPE, "event_ids": [event] });
    let request = client.post(format!("{}/v1/events/erase", server.base));
    let reply = request.bearer_auth(NEW_TOKEN).json(&erase).send().await.unwrap();
    let id = reply.json::<Value>().await.unwrap()["erasures"][0].as_str().unwrap().to_owned();
    let is_complete = async || {
        let request = client.get(format!("{}/v1/erasures/{id}", server.base));
        let reply = request.bearer_auth(NEW_TOKEN).send().await.unwrap();
        reply.json::<Value>().await.unwrap()["status"] == "complete"
    };
    let end = std::time::Instant::now() + Duration::from_secs(30);
    while !is_complete().await {
        assert!(std::time::Instant::now() < end);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn v12a_13_an_imported_store_is_backed_up_and_restored() {
    let folders = Folders::new();
    let (server, events) = filled(&folders).await;
    drop(server);
    run(folders.export());
    run(folders.import("new"));
    let places = |command: &mut Command| {
        for (option, place) in [("backup", "copies"), ("ledger", "ledger"), ("mark", "mark")] {
            fs::create_dir_all(folders.at(place)).unwrap();
            let url = format!("file://{}", folders.at(place).display());
            command.args([format!("--{option}-url"), url]);
        }
    };
    let mut backup = tool("backup", &folders.at("new"));
    places(&mut backup);
    run(backup);
    // Both erasures after the checkpoint are in the ledger only, and so is one of the events.
    let mut serve = folders.serve("new");
    serve.stderr(Stdio::null());
    places(&mut serve);
    let server = Server::spawn(serve);
    erase(&server, &events[0]).await;
    let later = event_id(capture(&server.base, NEW_TOKEN, &body("3", "Too late")).await).await;
    erase(&server, &later).await;
    drop(server);
    let mut restore = tool("restore", &folders.at("restored"));
    places(&mut restore);
    run(restore);
    let mut export = tool("export", &folders.at("restored"));
    export.arg("--to").arg(folders.at("again"));
    run(export);
    let mut import = tool("import", &folders.at("moved"));
    import.arg("--from").arg(folders.at("again"));
    run(import);
    for name in ["restored", "moved"] {
        let server = with_token(&folders.at(name), NEW_TOKEN);
        assert_eq!(seen(&server, NEW_TOKEN, &events[0]).await.0, 404);
        assert_eq!(seen(&server, NEW_TOKEN, &later).await.0, 404);
        assert_eq!(seen(&server, NEW_TOKEN, &events[1]).await.0, 200);
    }
}

#[test]
fn stores_of_earlier_versions_are_exported_whole() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../anvay-storage/tests/fixtures");
    for (phase, events) in [("2", 21), ("5", 21), ("6a", 19), ("6c", 19)] {
        let folders = Folders::new();
        fs::create_dir(folders.at("data")).unwrap();
        let mut unpack = Command::new("tar");
        unpack.arg("-xzf").arg(fixtures.join(format!("phase-{phase}.tar.gz")));
        unpack.arg("-C").arg(folders.at("data"));
        run(unpack);
        run(folders.export());
        let said = String::from_utf8(run(folders.import("new")).stdout).unwrap();
        assert!(said.contains(&format!("{events} events")), "{phase}: {said}");
    }
}

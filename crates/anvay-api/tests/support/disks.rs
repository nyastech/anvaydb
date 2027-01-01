//! The folders of a server whose backups are tested, and the commands beside it.
#![allow(dead_code)]

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;
use tokio::time::sleep;

use crate::support::{Server, TOKEN, body, capture, command, event_id};

pub const PLACES: [(&str, &str); 3] =
    [("BACKUP", "checkpoints"), ("LEDGER", "ledger"), ("MARK", "mark")];
pub const SOON: Duration = Duration::from_secs(60);
pub const PAUSE: Duration = Duration::from_millis(20);

/// The folders of one test, as if on several machines.
pub struct Disks(TempDir);

impl Disks {
    pub fn new() -> Self {
        let disks = Self(tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap());
        for (_, place) in PLACES {
            fs::create_dir_all(disks.at("s3").join(place)).unwrap();
        }
        disks
    }

    pub fn at(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    pub fn place(&self, name: &str) -> PathBuf {
        self.at("s3").join(name)
    }

    pub fn set_folders<'a>(&self, command: &'a mut Command) -> &'a mut Command {
        for (name, place) in PLACES {
            command.env(
                format!("ANVAY_{name}_URL"),
                format!("file://{}", self.place(place).display()),
            );
        }
        command
    }

    pub fn server(&self, data: &str) -> Command {
        let mut command = command(&self.at(data));
        command.args(["--profile", "demo"]).env("ANVAY_DEMO_TOKEN", TOKEN);
        self.set_folders(&mut command);
        command.stderr(fs::File::create(self.at("log")).unwrap());
        command
    }

    pub fn log(&self) -> String {
        fs::read_to_string(self.at("log")).unwrap()
    }

    /// A command beside the server, which knows nothing of the places.
    pub fn tool(&self, name: &str, data: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_anvaydb"));
        command.arg(name).arg("--data-dir").arg(self.at(data));
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        command
    }

    pub fn state(&self, data: &str) -> Value {
        serde_json::from_str(&succeeded(&self.tool("backup-state", data).output().unwrap()))
            .unwrap()
    }

    pub async fn until(&self, data: &str, what: impl Fn(&Value) -> bool) -> Value {
        let end = Instant::now() + SOON;
        loop {
            let state = self.state(data);
            if what(&state) {
                return state;
            }
            assert!(Instant::now() < end, "{state}");
            sleep(PAUSE).await;
        }
    }

    pub fn checkpoints(&self) -> BTreeSet<String> {
        let manifests = files(&self.place("checkpoints")).into_iter();
        let manifests = manifests.filter(|file| file.ends_with("manifest.json"));
        let id = |file: PathBuf| {
            file.parent().unwrap().file_name().unwrap().to_str().unwrap().to_owned()
        };
        manifests.map(id).collect()
    }

    /// Makes the server unable to use a place, as when a disk is not mounted.
    pub fn take_away(&self, place: &str) {
        fs::rename(self.place(place), self.at("away")).unwrap();
    }

    pub fn bring_back(&self, place: &str) {
        fs::rename(self.at("away"), self.place(place)).unwrap();
    }

    /// A store in `data` with one event and one checkpoint.
    pub async fn with_checkpoint(&self) -> (Server, String) {
        let server = Server::spawn(self.server("data"));
        let event = store(&server, "first").await;
        self.until("data", |state| state["newest_checkpoint"].is_string()).await;
        (server, event)
    }
}

pub fn files(folder: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(files(&path));
        } else if path.is_file() {
            found.push(path);
        }
    }
    found
}

pub fn succeeded(output: &Output) -> String {
    let said = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(output.status.success(), "{said}{}", String::from_utf8_lossy(&output.stderr));
    said
}

pub fn refused(output: &Output) -> String {
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(!output.status.success(), "{said}");
    said
}

/// The ID that `backup` shows.
pub fn made(output: &Output) -> String {
    let said = succeeded(output);
    let id = said.strip_prefix("made checkpoint ").and_then(|rest| rest.split(' ').next());
    id.expect("it shows the ID").to_owned()
}

pub async fn store(server: &Server, key: &str) -> String {
    event_id(capture(&server.base, TOKEN, &body(key, key)).await).await
}

pub fn access(disks: &Disks, data: &str, args: &[&str]) -> Output {
    disks.tool("access", data).args(args).output().unwrap()
}

//! Keys that end soon, such as those of a role of AWS. Another program writes them to a file and
//! replaces it before they end. The file is read for each request, so none has old ones.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use object_store::aws::AwsCredential;
use object_store::{CredentialProvider, Error};
use serde::Deserialize;
use tokio::task::spawn_blocking;

const MOST_BYTES: u64 = 64 * 1024;
/// How many secrets to hide in messages: those of the last 100 keys or more, since an answer to a
/// request can come after the keys have changed. No request lasts nearly as long.
const HIDDEN: usize = 300;

/// As AWS writes them, such as `aws configure export-credentials`. All else in it is ignored.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Written {
    access_key_id: String,
    secret_access_key: String,
    session_token: Option<String>,
}

#[derive(Default)]
struct Known {
    last: Option<Arc<AwsCredential>>,
    secrets: Vec<String>,
    /// Whether the log already says that the file cannot be used.
    is_told: bool,
}

pub struct KeysFile {
    place: &'static str,
    path: PathBuf,
    known: Mutex<Known>,
    /// Held from the read until its keys are known.
    turn: tokio::sync::Mutex<()>,
}

impl std::fmt::Debug for KeysFile {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("KeysFile").field("path", &self.path).finish_non_exhaustive()
    }
}

impl KeysFile {
    /// Does not read it yet: whoever writes it can be later than the server.
    pub fn new(place: &'static str, path: PathBuf) -> Self {
        Self { place, path, known: Mutex::default(), turn: tokio::sync::Mutex::default() }
    }

    /// What no message may have in it.
    pub fn secrets(&self) -> Vec<String> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner).secrets.clone()
    }

    /// The keys to use after this try to read them. If it failed, the last ones may still be valid.
    fn take(&self, read: Result<AwsCredential, String>) -> Result<Arc<AwsCredential>, String> {
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        match read {
            Ok(keys) => Ok(known.take(self.place, keys)),
            Err(why) => known.keep(self.place, why),
        }
    }
}

impl Known {
    fn take(&mut self, place: &str, keys: AwsCredential) -> Arc<AwsCredential> {
        self.is_told = false;
        if let Some(last) = self.last.as_ref().filter(|last| ***last == keys) {
            return Arc::clone(last);
        }
        let secrets = [&keys.key_id, &keys.secret_key].into_iter().chain(&keys.token).cloned();
        self.secrets.splice(0..0, secrets);
        self.secrets.truncate(HIDDEN);
        tracing::info!(place, "took new keys from the file");
        Arc::clone(self.last.insert(Arc::new(keys)))
    }

    fn keep(&mut self, place: &str, why: String) -> Result<Arc<AwsCredential>, String> {
        let Some(last) = &self.last else { return Err(why) };
        if !self.is_told {
            tracing::warn!(place, why, "the last keys are used on");
            self.is_told = true;
        }
        Ok(Arc::clone(last))
    }
}

/// Fails without showing what is in the file.
fn read(path: &Path) -> Result<AwsCredential, String> {
    let file = path.display();
    let mut text = Vec::new();
    File::open(path)
        .and_then(|file| file.take(MOST_BYTES).read_to_end(&mut text))
        .map_err(|error| format!("the file with its keys, {file}, cannot be read: {error}"))?;
    let usable = |key: &String| !key.is_empty() && key.bytes().all(|byte| byte.is_ascii_graphic());
    let written: Option<Written> = serde_json::from_slice(&text).ok();
    let written = written.filter(|keys| {
        let both = [&keys.access_key_id, &keys.secret_access_key];
        both.into_iter().chain(&keys.session_token).all(usable)
    });
    let Written { access_key_id, secret_access_key, session_token } = written
        .ok_or_else(|| format!("the file {file} does not have keys as AWS writes them in JSON"))?;
    Ok(AwsCredential { key_id: access_key_id, secret_key: secret_access_key, token: session_token })
}

#[async_trait]
impl CredentialProvider for KeysFile {
    type Credential = AwsCredential;

    async fn get_credential(&self) -> object_store::Result<Arc<AwsCredential>> {
        // Or a slow read of an old file could take the place of newer keys.
        let _turn = self.turn.lock().await;
        let path = self.path.clone();
        let read = spawn_blocking(move || read(&path)).await;
        let read = read.unwrap_or_else(|_| Err("its keys were not read to the end".to_owned()));
        self.take(read).map_err(|why| Error::Generic { store: "S3", source: why.into() })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn written(id: &str) -> String {
        format!(r#"{{"Version":1,"AccessKeyId":"{id}","SecretAccessKey":"s","Expiration":"x"}}"#)
    }

    #[tokio::test]
    async fn a_file_that_breaks_leaves_the_last_keys_in_use() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keys.json");
        let keys = KeysFile::new("ledger", path.clone());
        let now = async || Some(keys.get_credential().await.ok()?.key_id.clone());
        assert_eq!(now().await, None);
        let broken = ["", "{", "[]", r#"{"AccessKeyId":"a"}"#, &written(""), &written("a\\nb")];
        for (at, text) in broken.iter().enumerate() {
            std::fs::write(&path, text).unwrap();
            assert_eq!(now().await, None, "{text}");
            let good = format!("id-{at}");
            std::fs::write(&path, written(&good)).unwrap();
            assert_eq!(now().await.as_ref(), Some(&good));
            std::fs::write(&path, text).unwrap();
            assert_eq!(now().await.as_ref(), Some(&good), "{text}");
            std::fs::remove_file(&path).unwrap();
            assert_eq!(now().await.as_ref(), Some(&good));
            keys.known.lock().unwrap().last = None;
        }
    }

    /// The file is a pipe at first, so the test decides when the first read ends.
    #[tokio::test]
    async fn a_slow_read_does_not_bring_old_keys_back() {
        let dir = tempfile::tempdir().unwrap();
        let (path, newer) = (dir.path().join("keys.json"), dir.path().join("newer"));
        assert!(std::process::Command::new("mkfifo").arg(&path).status().unwrap().success());
        let keys = Arc::new(KeysFile::new("ledger", path.clone()));
        let start = || {
            let keys = Arc::clone(&keys);
            tokio::spawn(async move { keys.get_credential().await.unwrap().key_id.clone() })
        };
        let slow = start();
        let pipe = path.clone();
        // Opens only once the slow read has it open too.
        let open = move || File::options().write(true).open(pipe).unwrap();
        let mut pipe = spawn_blocking(open).await.unwrap();
        std::fs::write(&newer, written("new")).unwrap();
        std::fs::rename(&newer, &path).unwrap();
        let next = start();
        // Time for the next one to overtake, which it must not.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        std::io::Write::write_all(&mut pipe, written("old").as_bytes()).unwrap();
        drop(pipe);
        assert_eq!((slow.await.unwrap(), next.await.unwrap()), ("old".into(), "new".into()));
        // With nothing to read, the last ones count.
        std::fs::remove_file(&path).unwrap();
        assert_eq!(start().await.unwrap(), "new");
    }

    #[tokio::test]
    async fn no_message_shows_what_is_in_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keys.json");
        // A key that is a number would be named by the parser.
        std::fs::write(&path, r#"{"AccessKeyId":"a","SecretAccessKey":73519}"#).unwrap();
        let keys = KeysFile::new("ledger", path.clone());
        let said = keys.get_credential().await.unwrap_err().to_string();
        assert!(said.contains("as AWS writes them") && !said.contains("73519"), "{said}");
        for at in 0..150 {
            std::fs::write(&path, written(&format!("id-{at}"))).unwrap();
            keys.get_credential().await.unwrap();
        }
        let hidden = keys.secrets();
        assert!(hidden.len() <= HIDDEN);
        assert!(
            ["id-149", "id-50", "s"].iter().all(|key| hidden.iter().any(|secret| secret == key))
        );
        assert!(!format!("{keys:?}").contains("id-149"));
    }
}

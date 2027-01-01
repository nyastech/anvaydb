//! A running server has the store to itself, so commands reach it through a socket in the data
//! directory. Only the user of the server, and root, can use it.

use std::fs::{Permissions, metadata, remove_file, set_permissions, symlink_metadata};
use std::io::{ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anvay_storage::Store;
use anvay_worker::now;
use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;
use tokio::task::{JoinSet, spawn_blocking};
use tokio::time::{sleep, timeout};

use super::{AccessCommand, run_access_command};
use crate::backups::{BackupCommand, Progress, WAITS};
use crate::serve::signal;

const NAME: &str = "access.sock";
const MAX_COMMAND_BYTES: u64 = 1024 * 1024;
/// How long a command may take to arrive, and its answer to be read.
const PATIENCE: Duration = Duration::from_secs(5);
/// The answer comes once the change is on the disk.
const ANSWER_PATIENCE: Duration = Duration::from_secs(60);
/// More than anyone types at once. The rest wait.
const MAX_COMMANDS: usize = 16;
const PAUSE: Duration = Duration::from_millis(100);

pub struct AccessSocket {
    listener: UnixListener,
    path: PathBuf,
    owner: u32,
}

impl AccessSocket {
    /// Only for who has opened the store of this folder: a socket that is there is then of a
    /// server that was killed. The path of a socket may have only about 100 bytes. Without one,
    /// all else still works.
    #[must_use]
    pub fn open(data_dir: &Path) -> Option<Self> {
        Self::bind(data_dir)
            .inspect_err(|error| {
                tracing::warn!(%error, "access can be changed and checkpoints asked for only while this server is stopped");
            })
            .ok()
    }

    fn bind(data_dir: &Path) -> std::io::Result<Self> {
        let path = data_dir.join(NAME);
        // Anything else with this name is not the server's to remove. Binding fails then.
        if is_socket(&path) {
            remove_file(&path)?;
        }
        let listener = UnixListener::bind(&path)?;
        set_permissions(&path, Permissions::from_mode(0o600))?;
        let owner = metadata(&path)?.uid();
        Ok(Self { listener, path, owner })
    }

    /// Runs commands until the server stops. Returns once none is under way.
    /// Without places for backups, there is no progress.
    pub(crate) async fn run(
        self, store: Arc<Store>, progress: Option<Progress>, stopped: watch::Receiver<bool>,
    ) {
        let mut stop = Box::pin(signal(stopped));
        let mut commands = JoinSet::new();
        loop {
            while commands.len() >= MAX_COMMANDS {
                commands.join_next().await;
            }
            tokio::select! {
                () = &mut stop => break,
                accepted = self.listener.accept() => match accepted {
                    Ok((stream, _)) if self.may_use(&stream) => {
                        commands.spawn(answer(stream, Arc::clone(&store), progress.clone()));
                    }
                    Ok(_) => tracing::warn!("another user tried to change access"),
                    Err(error) => {
                        tracing::warn!(%error, "cannot take commands about access now");
                        sleep(PAUSE).await;
                    }
                },
                Some(_) = commands.join_next(), if !commands.is_empty() => {}
            }
        }
        // While the store is still open, or this could be the socket of the next server.
        let _ = remove_file(&self.path);
        while commands.join_next().await.is_some() {}
    }

    fn may_use(&self, stream: &UnixStream) -> bool {
        stream.peer_cred().is_ok_and(|peer| peer.uid() == self.owner || peer.uid() == 0)
    }
}

async fn read(stream: &mut UnixStream) -> Result<Vec<u8>, String> {
    let mut sent = Vec::new();
    let mut stream = stream.take(MAX_COMMAND_BYTES + 1);
    match timeout(PATIENCE, stream.read_to_end(&mut sent)).await {
        Err(_) => Err("the command did not arrive in time".to_owned()),
        Ok(Err(error)) => Err(error.to_string()),
        Ok(Ok(_)) if sent.len() as u64 > MAX_COMMAND_BYTES => {
            Err("the command is too long".to_owned())
        }
        Ok(Ok(_)) => Ok(sent),
    }
}

/// Blocks. A list can be long, so its JSON is written here too.
fn run_sent(
    store: &Store, progress: Option<&Progress>, sent: &[u8],
) -> serde_json::Result<Vec<u8>> {
    if let Ok(command) = serde_json::from_slice::<BackupCommand>(sent) {
        let none = || "this server stores nothing outside; start it with --ledger-url".to_owned();
        let done = progress.ok_or_else(none).and_then(|progress| progress.run(store, command));
        return serde_json::to_vec(&done);
    }
    // Another copy of the store may be the one whose access counts.
    if progress.is_some_and(Progress::waits) {
        return serde_json::to_vec(&Err::<Value, _>(format!("{WAITS}; nothing was changed")));
    }
    let command = serde_json::from_slice(sent).map_err(|error| format!("not a command: {error}"));
    serde_json::to_vec(&command.and_then(|command| run_access_command(store, command, now())))
}

async fn answer(mut stream: UnixStream, store: Arc<Store>, progress: Option<Progress>) {
    let refuse = |refusal: String| serde_json::to_vec(&Err::<Value, _>(refusal));
    let reply = match read(&mut stream).await {
        Ok(sent) => spawn_blocking(move || run_sent(&store, progress.as_ref(), &sent))
            .await
            .unwrap_or_else(|_| refuse("the command failed".to_owned())),
        Err(refusal) => refuse(refusal),
    };
    let Ok(reply) = reply else { return };
    if !matches!(timeout(PATIENCE, stream.write_all(&reply)).await, Ok(Ok(()))) {
        tracing::warn!("nobody read the answer to a command");
    }
}

/// Not for a link to one.
fn is_socket(path: &Path) -> bool {
    symlink_metadata(path).is_ok_and(|found| found.file_type().is_socket())
}

/// What a command is sent as, and what to do if its answer is lost.
pub trait Sent: Serialize {
    const IF_LOST: &str;
}

impl Sent for AccessCommand {
    const IF_LOST: &str = "look with `list` if it was done";
}

impl Sent for BackupCommand {
    const IF_LOST: &str = "a checkpoint may still be made; look with `backup-state`";
}

/// Lets the server that runs on this folder do it. `None` if there is no server.
///
/// # Errors
/// Fails with the reason that the server gives, or if its answer does not arrive.
#[must_use]
pub fn ask_server(data_dir: &Path, command: &impl Sent) -> Option<Result<Value, String>> {
    ask_within(ANSWER_PATIENCE, data_dir, command)
}

fn ask_within<T: Sent>(
    patience: Duration, data_dir: &Path, command: &T,
) -> Option<Result<Value, String>> {
    let command = match serde_json::to_vec(command) {
        Ok(command) => command,
        Err(error) => return Some(Err(error.to_string())),
    };
    // Also without a server, so that a command does not depend on whether one runs.
    if command.len() as u64 > MAX_COMMAND_BYTES {
        return Some(Err("the command is too long; use several".to_owned()));
    }
    let path = data_dir.join(NAME);
    // A server makes no link, and one could lead to the server of another store.
    if !is_socket(&path) {
        return None;
    }
    // Connecting to a server that hangs can block without an end, and it takes no time limit. So
    // another thread does it all. Whoever takes the turn first decides whether the command is sent.
    let turn = Arc::new(AtomicBool::new(false));
    let (sender, receiver) = std::sync::mpsc::channel();
    let its_turn = Arc::clone(&turn);
    std::thread::spawn(move || {
        sender.send(exchange(&path, &command, patience, &its_turn, T::IF_LOST))
    });
    receiver.recv_timeout(patience).unwrap_or_else(|_| {
        let was_sent = turn.swap(true, Ordering::AcqRel);
        let what = if was_sent { T::IF_LOST } else { "nothing was changed" };
        Some(Err(format!("the server did not answer in time; {what}")))
    })
}

fn exchange(
    path: &Path, command: &[u8], patience: Duration, turn: &AtomicBool, if_lost: &str,
) -> Option<Result<Value, String>> {
    let mut stream = match std::os::unix::net::UnixStream::connect(path) {
        Ok(stream) => stream,
        // The last is for a path that is too long for a socket, so a server has none either.
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused | ErrorKind::InvalidInput
            ) =>
        {
            return None;
        }
        Err(error) => return Some(Err(format!("cannot reach the server: {error}"))),
    };
    if turn.swap(true, Ordering::AcqRel) {
        return Some(Err("too late".to_owned()));
    }
    let mut ask = || {
        let mut reply = Vec::new();
        stream.set_read_timeout(Some(patience))?;
        stream.set_write_timeout(Some(patience))?;
        stream.write_all(command)?;
        stream.shutdown(Shutdown::Write)?;
        stream.read_to_end(&mut reply)?;
        Ok::<_, std::io::Error>(serde_json::from_slice(&reply)?)
    };
    let lost = |error| format!("the answer of the server was lost ({error}); {if_lost}");
    Some(ask().unwrap_or_else(|error| Err(lost(error))))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use anvay_storage::Options;
    use tokio::time::Instant;

    use super::*;

    async fn send(data_dir: &Path, bytes: &[u8]) -> UnixStream {
        let mut stream = UnixStream::connect(data_dir.join(NAME)).await.unwrap();
        // The server may have closed it already.
        let _ = stream.write_all(bytes).await;
        stream
    }

    async fn reply(mut stream: UnixStream) -> String {
        let _ = stream.shutdown().await;
        let mut reply = Vec::new();
        let _ = stream.read_to_end(&mut reply).await;
        String::from_utf8(reply).unwrap()
    }

    #[tokio::test]
    async fn a_server_that_hangs_does_not_hold_a_command_forever() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(NAME);
        let socket = tokio::net::UnixSocket::new_stream().unwrap();
        socket.bind(&path).unwrap();
        // Nobody takes these. Once the queue is full, connecting blocks too.
        let listener = socket.listen(1).unwrap();
        let command = AccessCommand::List { tenant: None };
        let mut sent = 0;
        for _ in 0..4 {
            let said = ask_within(Duration::from_millis(300), dir.path(), &command);
            let said = said.unwrap().unwrap_err();
            sent += usize::from(!said.contains("nothing was changed"));
        }
        assert!((1..4).contains(&sent), "{sent}");
        // Now somebody does. What was given up does not arrive any more.
        let mut arrived = 0;
        for _ in 0..4 {
            let mut stream = listener.accept().await.unwrap().0;
            let mut command = Vec::new();
            stream.read_to_end(&mut command).await.unwrap();
            arrived += usize::from(!command.is_empty());
        }
        assert_eq!(arrived, sent);
    }

    #[test]
    fn a_command_that_a_server_would_refuse_is_refused_without_one() {
        let dir = tempfile::tempdir().unwrap();
        let scope = format!("org:{}", "a".repeat(100));
        let scopes = vec![anvay_core::ScopePath::parse(&scope).unwrap(); 10_000];
        let (actor, actions) = (serde_json::from_str("\"agent:a\"").unwrap(), vec![]);
        let command = AccessCommand::Withdraw { tenant: None, actor, scopes, actions };
        assert!(ask_server(dir.path(), &command).unwrap().unwrap_err().contains("too long"));
    }

    #[tokio::test]
    async fn another_file_with_the_name_of_the_socket_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(NAME);
        std::fs::write(&path, "mine").unwrap();
        assert!(AccessSocket::open(dir.path()).is_none());
        assert_eq!(std::fs::read(&path).unwrap(), b"mine");
        remove_file(&path).unwrap();
        // One that a killed server left is replaced.
        drop(AccessSocket::open(dir.path()).unwrap());
        assert!(AccessSocket::open(dir.path()).is_some());
    }

    #[tokio::test]
    async fn v02c_10_only_the_own_user_gets_through_and_nobody_blocks_others() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path(), Options::default()).unwrap());
        let command = br#""new_tenant""#;
        let (stop, stopped) = watch::channel(false);
        let mut socket = AccessSocket::bind(dir.path()).unwrap();
        assert_eq!(metadata(&socket.path).unwrap().mode() & 0o777, 0o600);
        // As if the server had another user than this test.
        let owner = std::mem::replace(&mut socket.owner, u32::MAX - 1);
        if owner != 0 {
            let other = tokio::spawn(socket.run(Arc::clone(&store), None, stopped));
            assert_eq!(reply(send(dir.path(), command).await).await, "");
            assert_eq!(store.tenants().unwrap().len(), 0);
            stop.send(true).unwrap();
            other.await.unwrap();
        }

        let (stop, stopped) = watch::channel(false);
        let socket = AccessSocket::bind(dir.path()).unwrap();
        let running = tokio::spawn(socket.run(Arc::clone(&store), None, stopped));
        let silent = send(dir.path(), b"").await;
        let half = send(dir.path(), br#""new_"#).await;
        assert!(reply(send(dir.path(), b"nonsense").await).await.contains("not a command"));
        let more = br#"{"list":{"tenant":null,"token":"a"}}"#;
        assert!(reply(send(dir.path(), more).await).await.contains("not a command"));
        let long = vec![b' '; usize::try_from(MAX_COMMAND_BYTES).unwrap() + 1];
        assert!(reply(send(dir.path(), &long).await).await.contains("too long"));
        assert_eq!(store.tenants().unwrap().len(), 0);
        assert!(reply(send(dir.path(), command).await).await.contains(r#""tenant""#));
        assert_eq!(store.tenants().unwrap().len(), 1);
        // One whose sender goes away without its end is not run, and a stop does not wait for good.
        drop(silent);
        let told = Instant::now();
        stop.send(true).unwrap();
        running.await.unwrap();
        assert!(told.elapsed() < 2 * PATIENCE);
        assert!(reply(half).await.contains("did not arrive in time"));
        assert_eq!(store.tenants().unwrap().len(), 1);
        assert!(!dir.path().join(NAME).exists());
    }
}

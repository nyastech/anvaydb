//! The `anvaydb` server executable.

mod access_options;
mod backup_command;
mod backup_options;
mod embedding_options;
mod suggestion_options;
mod tls_options;
mod transfer;

use std::error::Error;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anvay_api::{AccessSocket, Backups, Config, DEMO_TENANT, Limits, Models};
use anvay_backup::{Code, Places, Publisher, Wanted};
use anvay_core::{Action, Grant, Principal, ScopePath};
use anvay_embedding::Embeddings;
use anvay_index::TextIndex;
use anvay_storage::{Options, Store};
use anvay_worker::Fingerprinter;
use clap::{Args, Parser, Subcommand, ValueEnum};
use tokio::net::{TcpListener, TcpSocket};
use tokio::runtime::Runtime;
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::spawn_blocking;
use uuid::Uuid;

use crate::access_options::AccessOptions;
use crate::backup_command::{BackupOptions, StateOptions};
use crate::backup_options::PlaceOptions;
use crate::embedding_options::EmbeddingOptions;
use crate::suggestion_options::SuggestionOptions;
use crate::tls_options::{HealthOptions, TlsOptions};
use crate::transfer::{ExportOptions, ImportOptions};

/// An error that can come from another thread.
type Failure = Box<dyn Error + Send + Sync>;

fn local(error: Failure) -> Box<dyn Error> {
    error
}

const DEMO_ACTOR: &str = "agent:prospector";
const DEMO_SCOPE: &str = "org:demo/dept:sales/agent:prospector";
/// How long storage calls may take to finish at the end.
const LAST_CALLS: Duration = Duration::from_secs(5);
/// Clients that may wait to be let in, as with a listener of the library.
const WAITING: u32 = 1024;
const MIN_TOKEN_BYTES: usize = 32;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct ServeOptions {
    #[arg(long)]
    data_dir: PathBuf,
    /// Clients on other machines can connect only if this is not a loopback
    /// address. Then use `--tls-cert`, or put a TLS proxy in front.
    #[arg(long, env = "ANVAY_LISTEN", default_value = "127.0.0.1:3141")]
    listen: SocketAddr,
    #[command(flatten)]
    tls: TlsOptions,
    /// Also serve metrics here, at `/metrics`. They need no login, so this
    /// address must be private.
    #[arg(long)]
    metrics_listen: Option<SocketAddr>,
    /// Enables synthetic demo access. Never use it with real data. The
    /// token comes only from `ANVAY_DEMO_TOKEN`, since other users of the
    /// machine can read a command line.
    #[arg(long)]
    profile: Option<Profile>,
    #[command(flatten)]
    embedding: EmbeddingOptions,
    #[command(flatten)]
    suggestion: SuggestionOptions,
    #[command(flatten)]
    places: PlaceOptions,
    #[command(flatten)]
    keep: KeepOptions,
    /// Seconds between two checkpoints. Making one takes time too, so by default this is an
    /// hour less than the day that the newest one may be old.
    #[arg(long, env = "ANVAY_BACKUP_INTERVAL", default_value_t = 82_800,
        value_parser = clap::value_parser!(u64).range(60..=31_536_000))]
    backup_interval: u64,
    /// Serves only once the place for the mark has told that no other copy of this store has taken
    /// over, and tries until then. Without this, a server that cannot reach it starts all the
    /// same. Use it where a machine can come back with an old disk.
    #[arg(long, env = "ANVAY_WAIT_FOR_MARK")]
    wait_for_mark: bool,
    /// Gives up the backups that this store had. Without the three URLs, an erasure stays at
    /// `recording` otherwise, since a checkpoint could bring it back. Delete all of them first.
    #[arg(long, conflicts_with_all = ["backup", "ledger", "mark"])]
    forget_backups: bool,
}

#[derive(Args)]
struct KeepOptions {
    /// How many checkpoints to keep. The oldest are deleted. Until then, they still have
    /// what was erased since.
    #[arg(long, env = "ANVAY_BACKUP_KEEP", default_value_t = 7,
        value_parser = clap::value_parser!(u16).range(1..))]
    backup_keep: u16,
}

#[derive(Args)]
struct RestoreOptions {
    /// An empty folder, or one that an earlier try did not finish.
    #[arg(long)]
    data_dir: PathBuf,
    #[command(flatten)]
    places: PlaceOptions,
    /// The ID of a checkpoint. Without it, the newest is taken.
    #[arg(long)]
    checkpoint: Option<Uuid>,
    /// Needed only if there are checkpoints of several stores.
    #[arg(long)]
    store_id: Option<Uuid>,
    /// The code from the error of an earlier try. This applies the last changes of the ledger
    /// although they have no mark. Whoever can write to the ledger could have added them, so
    /// look at them first. It also gives up the other changes that the error names, for good.
    #[arg(long, value_name = "CODE")]
    accept_unmarked: Option<Code>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the server.
    Serve(Box<ServeOptions>),
    /// Give, show and withdraw access, while the server runs or is stopped.
    Access(AccessOptions),
    /// Make a checkpoint now, while the server runs or is stopped.
    Backup(BackupOptions),
    /// Show whether the backups of a running server work, as one line of JSON.
    BackupState(StateOptions),
    /// Make a store from a checkpoint, with every erasure and change of access since.
    Restore(RestoreOptions),
    /// Write all of a tenant to files that need no server, while the server is stopped.
    Export(ExportOptions),
    /// Make a new store from an export.
    Import(ImportOptions),
    /// Succeed if the server at this address can store events now.
    Health(HealthOptions),
}

#[derive(Clone, Copy, ValueEnum)]
enum Profile {
    Demo,
}

/// The characters a bearer token may contain (RFC 6750). Any other token could
/// be stored but never sent.
const fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'+' | b'/' | b'=')
}

fn provision_demo(store: &Store, token: &str) -> Result<(), Box<dyn Error>> {
    let principal = Principal::parse(DEMO_ACTOR)?;
    let scope = ScopePath::parse(DEMO_SCOPE)?;
    let grants = [
        Action::Capture,
        Action::Lookup,
        Action::Recall,
        Action::Operate,
        Action::Assert,
        Action::Decide,
        Action::Erase,
    ]
    .map(|action| Grant {
        principal: principal.clone(),
        scope: scope.clone(),
        action,
        expires_at: None,
        revoked: false,
    });
    Ok(store.provision(DEMO_TENANT, &principal, token, &grants)?)
}

fn set_demo_access(store: &Store, token: Option<&str>) -> Result<(), Box<dyn Error>> {
    match token {
        Some(token) => provision_demo(store, token),
        // An earlier demo run must not leave its access behind.
        None => Ok(store.revoke_credentials(DEMO_TENANT)?),
    }
}

/// Starts listening for stop signals now, and returns a future that ends when
/// one arrives.
fn stop_signal() -> std::io::Result<impl Future<Output = ()>> {
    let (mut terminate, mut interrupt) =
        (signal(SignalKind::terminate())?, signal(SignalKind::interrupt())?);
    Ok(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    })
}

async fn run() -> Result<(), Box<dyn Error>> {
    match Cli::parse().command {
        Command::Health(options) => options.check(),
        Command::Serve(options) => serve(*options).await,
        Command::Access(options) => spawn_blocking(|| options.run()).await?.map_err(local),
        Command::Backup(options) => options.run().await,
        Command::BackupState(options) => spawn_blocking(|| options.run()).await?.map_err(local),
        Command::Restore(options) => restore(options).await,
        Command::Export(options) => spawn_blocking(|| options.run()).await?.map_err(local),
        Command::Import(options) => spawn_blocking(|| options.run()).await?.map_err(local),
    }
}

/// Opens a store that is there. Without one, [`Store::open`] would make it.
fn open_existing(data_dir: &Path) -> Result<Store, Failure> {
    if !data_dir.join("FORMAT").try_exists()? {
        return Err("there is no store in this folder".into());
    }
    Ok(Store::open(data_dir, Options::default())?)
}

async fn restore(options: RestoreOptions) -> Result<(), Box<dyn Error>> {
    let RestoreOptions { data_dir, places, checkpoint, store_id, accept_unmarked } = options;
    let places = places.all(&data_dir).await?;
    let wanted = Wanted { checkpoint, store_id, accept_unmarked };
    let done = anvay_backup::restore(&places, &data_dir, wanted).await?;
    let made_at = done.made_at.to_rfc3339()?;
    writeln!(
        std::io::stdout(),
        "restored checkpoint {} of {made_at}, with {} changes of access and erasures since.\n\
         Whatever was stored after the checkpoint is lost. So is each erasure and change of\n\
         access that was still pending when the server was lost. Start this one where only\n\
         you can reach it, repeat those, and only then let others use it.",
        done.checkpoint,
        done.changes
    )?;
    Ok(())
}

fn demo_token(profile: Option<Profile>) -> Result<Option<String>, &'static str> {
    let Some(Profile::Demo) = profile else { return Ok(None) };
    let token = std::env::var("ANVAY_DEMO_TOKEN").ok();
    token
        .filter(|token| token.len() >= MIN_TOKEN_BYTES && token.bytes().all(is_token_byte))
        .ok_or(
            "the demo profile needs ANVAY_DEMO_TOKEN with at least 32 letters, digits or -._~+/=",
        )
        .map(Some)
}

/// Nothing is asked of the places yet.
async fn backups(
    store: &Arc<Store>, places: Option<Arc<Places>>, interval: u64, keep: &KeepOptions,
    forget: bool,
) -> Result<Option<Backups>, Box<dyn Error>> {
    let Some(places) = places else {
        if forget {
            let store = Arc::clone(store);
            spawn_blocking(move || store.forget_stored()).await??;
        } else if store.expects_stored() {
            tracing::warn!(
                "changes are no longer stored outside, so a restore may undo them, and no \
                 erasure completes; set --ledger-url and --mark-url again, or delete all \
                 checkpoints and use --forget-backups"
            );
        }
        return Ok(None);
    };
    let publisher = Publisher::new(Arc::clone(store), Arc::clone(&places));
    let (interval, keep) = (Duration::from_secs(interval), keep.backup_keep.into());
    Ok(Some(Backups::new(publisher, places, interval, keep)))
}

/// Takes an address, so that a busy one changes nothing. Clients cannot connect before it listens.
fn take(address: SocketAddr) -> std::io::Result<TcpSocket> {
    let socket = if address.is_ipv4() { TcpSocket::new_v4() } else { TcpSocket::new_v6() }?;
    // As for any server, or a new one could not follow an old one for a minute.
    socket.set_reuseaddr(true)?;
    socket.bind(address)?;
    // Or another server could take it too, as long as neither listens.
    socket.set_reuseaddr(false)?;
    Ok(socket)
}

/// Lets clients connect, and tells where.
fn listen_on(
    socket: TcpSocket, metrics: Option<TcpSocket>, encrypted: bool,
) -> std::io::Result<(TcpListener, Option<TcpListener>)> {
    let listen = |socket: TcpSocket| {
        // Its connections get this from it, and those that linger must not keep the next server out.
        socket.set_reuseaddr(true)?;
        socket.listen(WAITING)
    };
    let (listener, metrics) = (listen(socket)?, metrics.map(listen).transpose()?);
    let scheme = if encrypted { "https" } else { "http" };
    writeln!(std::io::stdout(), "listening on {scheme}://{}", listener.local_addr()?)?;
    if let Some(metrics) = &metrics {
        // Not on stdout, which whoever reads the address above may have closed.
        tracing::info!("metrics on http://{}/metrics", metrics.local_addr()?);
    }
    Ok((listener, metrics))
}

async fn serve(options: ServeOptions) -> Result<(), Box<dyn Error>> {
    let ServeOptions { data_dir, listen, metrics_listen, profile, embedding, suggestion, .. } =
        options;
    let ServeOptions { places, keep, tls, backup_interval, forget_backups, wait_for_mark, .. } =
        options;
    let places = places.places(&data_dir).await?;
    // Not left to the parser, for which `false` in the environment would need the mark too.
    if wait_for_mark && places.is_none() {
        return Err("--wait-for-mark needs --ledger-url and --mark-url".into());
    }
    // Checked before the store opens, so a refused start changes no files.
    let copies = embedding.copies();
    let (provider, suggester) = (embedding.provider()?, suggestion.suggester()?);
    let (demo_token, tls) = (demo_token(profile)?, tls.read()?);
    // First, so a busy address changes neither the store nor its access.
    let (socket, metrics) = (take(listen)?, metrics_listen.map(take).transpose()?);
    // Before anything that can take long.
    let mut stop = Box::pin(stop_signal()?);
    let options = Options { vectors: provider.is_some(), copies, ..Options::default() };
    let store = Arc::new(Store::open(&data_dir, options)?);
    // Before anything is changed here, since another copy of the store may be the one to use.
    let mut backups = backups(&store, places, backup_interval, &keep, forget_backups).await?;
    if let Some(backups) = &mut backups
        && !backups.may_serve(wait_for_mark, &store, &data_dir, &mut stop).await?
    {
        return Ok(());
    }
    set_demo_access(&store, demo_token.as_deref())?;
    let index = Arc::new(TextIndex::open(Arc::clone(&store), &data_dir));
    let embeddings = provider.map(|provider| Embeddings::new(Arc::clone(&store), provider));
    let embeddings = embeddings.transpose()?.map(Arc::new);
    // Before the address is announced, since a command may follow at once.
    let access = AccessSocket::open(&data_dir);
    let (listener, metrics) = listen_on(socket, metrics, tls.is_some())?;
    let config = Config {
        processor: Fingerprinter,
        jobs: anvay_worker::Options::default(),
        limits: Limits::default(),
        tls,
        models: Models { embeddings, suggester: suggester.map(Arc::new) },
        backups,
        access,
    };
    anvay_api::serve(store, index, config, listener, metrics, stop).await?;
    Ok(())
}

fn main() -> ExitCode {
    tracing_subscriber::fmt().with_writer(std::io::stderr).init();
    let result = Runtime::new().map_err(Into::into).and_then(|runtime| {
        let result = runtime.block_on(run());
        // A call that waits for a disk may never end. Cutting it off is like a crash.
        runtime.shutdown_timeout(LAST_CALLS);
        result
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!("{error}");
            ExitCode::FAILURE
        }
    }
}

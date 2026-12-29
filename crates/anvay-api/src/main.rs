//! The `anvaydb` server executable.

mod access_options;
mod backup_options;
mod embedding_options;
mod suggestion_options;
mod transfer;

use std::error::Error;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anvay_api::{
    AccessSocket, Backups, Config, DEMO_TENANT, Limits, Models, check_ledger, try_back_up,
};
use anvay_backup::{Code, Places, Publisher, Wanted};
use anvay_core::{Action, Grant, Principal, ScopePath};
use anvay_embedding::Embeddings;
use anvay_index::TextIndex;
use anvay_storage::{Options, Store};
use anvay_worker::Fingerprinter;
use clap::{Args, Parser, Subcommand, ValueEnum};
use tokio::net::TcpListener;
use tokio::runtime::Runtime;
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::spawn_blocking;
use uuid::Uuid;

use crate::access_options::AccessOptions;
use crate::backup_options::PlaceOptions;
use crate::embedding_options::EmbeddingOptions;
use crate::suggestion_options::SuggestionOptions;
use crate::transfer::{ExportOptions, ImportOptions};

/// An error that can come from another thread.
type Failure = Box<dyn Error + Send + Sync>;

fn local(error: Failure) -> Box<dyn Error> {
    error
}

const DEMO_ACTOR: &str = "agent:prospector";
const DEMO_SCOPE: &str = "org:demo/dept:sales/agent:prospector";
const HEALTH_TIMEOUT: Duration = Duration::from_secs(3);
/// How long storage calls may take to finish at the end.
const LAST_CALLS: Duration = Duration::from_secs(5);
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
    /// address. Requests are not encrypted, so put a TLS proxy in front.
    #[arg(long, env = "ANVAY_LISTEN", default_value = "127.0.0.1:3141")]
    listen: SocketAddr,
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
struct BackupOptions {
    #[arg(long)]
    data_dir: PathBuf,
    #[command(flatten)]
    places: PlaceOptions,
    #[command(flatten)]
    keep: KeepOptions,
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
    /// Make a checkpoint while the server is stopped.
    Backup(BackupOptions),
    /// Make a store from a checkpoint, with every erasure and change of access since.
    Restore(RestoreOptions),
    /// Write all of a tenant to files that need no server, while the server is stopped.
    Export(ExportOptions),
    /// Make a new store from an export.
    Import(ImportOptions),
    /// Succeed if the server at this address can store events now.
    Health {
        /// The address given to `--listen`.
        #[arg(long, env = "ANVAY_LISTEN", default_value = "127.0.0.1:3141")]
        address: SocketAddr,
    },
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

fn check_health(mut address: SocketAddr) -> Result<(), Box<dyn Error>> {
    // A server that listens on every address also listens on this machine's own.
    match address.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => address.set_ip(Ipv4Addr::LOCALHOST.into()),
        IpAddr::V6(ip) if ip.is_unspecified() => address.set_ip(Ipv6Addr::LOCALHOST.into()),
        _ => {}
    }
    let mut stream = TcpStream::connect_timeout(&address, HEALTH_TIMEOUT)?;
    stream.set_read_timeout(Some(HEALTH_TIMEOUT))?;
    write!(stream, "GET /v1/admin/ready HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n")?;
    let mut status = [0; 12];
    stream.read_exact(&mut status)?;
    if status == *b"HTTP/1.1 200" { Ok(()) } else { Err("the server is not ready".into()) }
}

async fn run() -> Result<(), Box<dyn Error>> {
    match Cli::parse().command {
        Command::Health { address } => check_health(address),
        Command::Serve(options) => serve(*options).await,
        Command::Access(options) => spawn_blocking(|| options.run()).await?.map_err(local),
        Command::Backup(options) => back_up(options).await,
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

async fn back_up(options: BackupOptions) -> Result<(), Box<dyn Error>> {
    let BackupOptions { data_dir, places, keep } = options;
    let places = places.all(&data_dir).await?;
    let store = spawn_blocking(move || open_existing(&data_dir)).await?.map_err(local)?;
    let store = Arc::new(store);
    let kept = try_back_up(&store, &places, keep.backup_keep.into()).await?;
    writeln!(std::io::stdout(), "made checkpoint {} with {} bytes", kept.id, kept.bytes)?;
    Ok(())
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
    let mut publisher = Publisher::new(Arc::clone(store), Arc::clone(&places));
    check_ledger(&mut publisher).await?;
    let (interval, keep) = (Duration::from_secs(interval), keep.backup_keep.into());
    Ok(Some(Backups::new(publisher, places, interval, keep)))
}

async fn serve(options: ServeOptions) -> Result<(), Box<dyn Error>> {
    let ServeOptions { data_dir, listen, metrics_listen, profile, .. } = options;
    let ServeOptions { embedding, suggestion, places, keep, .. } = options;
    let ServeOptions { backup_interval, forget_backups, .. } = options;
    let places = places.places(&data_dir).await?;
    // Checked before the store opens, so a refused start changes no files.
    let copies = embedding.copies();
    let (provider, suggester) = (embedding.provider()?, suggestion.suggester()?);
    let demo_token = demo_token(profile)?;
    // Bound first, so a busy address changes neither the store nor its access.
    let listener = TcpListener::bind(listen).await?;
    let metrics = match metrics_listen {
        Some(address) => Some(TcpListener::bind(address).await?),
        None => None,
    };
    let options = Options { vectors: provider.is_some(), copies, ..Options::default() };
    let store = Arc::new(Store::open(&data_dir, options)?);
    // Before anything is changed here, since another copy of the store may be the one to use.
    let backups = backups(&store, places, backup_interval, &keep, forget_backups).await?;
    set_demo_access(&store, demo_token.as_deref())?;
    let index = Arc::new(TextIndex::open(Arc::clone(&store), &data_dir));
    let embeddings = match provider {
        Some(provider) => Some(Arc::new(Embeddings::new(Arc::clone(&store), provider)?)),
        None => None,
    };
    // Before the address is announced, since a stop signal or a command may follow at once.
    let (stop, access) = (stop_signal()?, AccessSocket::open(&data_dir));
    writeln!(std::io::stdout(), "listening on http://{}", listener.local_addr()?)?;
    if let Some(metrics) = &metrics {
        // Not on stdout, which whoever reads the address above may have closed.
        tracing::info!("metrics on http://{}/metrics", metrics.local_addr()?);
    }
    let config = Config {
        processor: Fingerprinter,
        jobs: anvay_worker::Options::default(),
        limits: Limits::default(),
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

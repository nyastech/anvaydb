//! The `anvaydb` server executable.

mod embedding_options;
mod suggestion_options;

use std::error::Error;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anvay_api::{Config, Limits, Models};
use anvay_core::{Action, Grant, Principal, ScopePath};
use anvay_embedding::Embeddings;
use anvay_index::TextIndex;
use anvay_storage::{Options, Store};
use anvay_worker::Fingerprinter;
use clap::{Args, Parser, Subcommand, ValueEnum};
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use uuid::Uuid;

use crate::embedding_options::EmbeddingOptions;
use crate::suggestion_options::SuggestionOptions;

const DEMO_TENANT: Uuid = Uuid::from_u128(0xde30);
const DEMO_ACTOR: &str = "agent:prospector";
const DEMO_SCOPE: &str = "org:demo/dept:sales/agent:prospector";
const HEALTH_TIMEOUT: Duration = Duration::from_secs(3);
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
}

#[derive(Subcommand)]
enum Command {
    /// Run the server.
    Serve(Box<ServeOptions>),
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
    }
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

async fn serve(options: ServeOptions) -> Result<(), Box<dyn Error>> {
    let ServeOptions { data_dir, listen, metrics_listen, profile, embedding, suggestion } = options;
    // Checked before the store opens, so a refused start changes no files.
    let (provider, suggester) = (embedding.provider()?, suggestion.suggester()?);
    let demo_token = demo_token(profile)?;
    // Bound first, so a busy address changes neither the store nor its access.
    let listener = TcpListener::bind(listen).await?;
    let metrics = match metrics_listen {
        Some(address) => Some(TcpListener::bind(address).await?),
        None => None,
    };
    let store =
        Store::open(&data_dir, Options { vectors: provider.is_some(), ..Options::default() })?;
    match demo_token {
        Some(token) => provision_demo(&store, &token)?,
        // An earlier demo run must not leave its access behind.
        None => store.revoke_credentials(DEMO_TENANT)?,
    }
    let store = Arc::new(store);
    let index = Arc::new(TextIndex::open(Arc::clone(&store), &data_dir));
    let embeddings = match provider {
        Some(provider) => Some(Arc::new(Embeddings::new(Arc::clone(&store), provider)?)),
        None => None,
    };
    // Before the address is announced, since a stop signal may follow at once.
    let stop = stop_signal()?;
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
    };
    anvay_api::serve(store, index, config, listener, metrics, stop).await?;
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt().with_writer(std::io::stderr).init();
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!("{error}");
            ExitCode::FAILURE
        }
    }
}

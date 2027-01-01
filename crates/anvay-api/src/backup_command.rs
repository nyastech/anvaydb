//! The commands `backup` and `backup-state`.

use std::error::Error;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anvay_api::{Asked, BackupCommand, Request, ask_server, try_back_up};
use anvay_backup::Kept;
use clap::Args;
use serde::de::DeserializeOwned;
use tokio::task::spawn_blocking;
use tokio::time::sleep;

use crate::access_options::explain;
use crate::backup_options::PlaceOptions;
use crate::{Failure, KeepOptions, local, open_existing};

/// How often to ask whether a checkpoint is ready.
const PAUSE: Duration = Duration::from_millis(500);

#[derive(Args)]
pub struct BackupOptions {
    /// If a server runs on this folder, it makes the checkpoint with its own settings, and those
    /// given here do not count. The command waits for it.
    #[arg(long)]
    data_dir: PathBuf,
    #[command(flatten)]
    places: PlaceOptions,
    #[command(flatten)]
    keep: KeepOptions,
}

#[derive(Args)]
pub struct StateOptions {
    /// The folder of a server that runs.
    #[arg(long)]
    data_dir: PathBuf,
}

/// Asks the server on this folder, if there is one.
async fn ask<T: DeserializeOwned>(
    data_dir: &Path, command: BackupCommand,
) -> Result<Option<T>, Failure> {
    let data_dir = data_dir.to_owned();
    let said = spawn_blocking(move || ask_server(&data_dir, &command)).await?;
    Ok(said.transpose()?.map(serde_json::from_value).transpose()?)
}

/// Waits for a checkpoint of the server. It is made even if this is stopped.
async fn until_made(data_dir: &Path, request: Request) -> Result<String, Failure> {
    loop {
        let asked = ask(data_dir, BackupCommand::Look(request)).await?;
        match asked.ok_or("the server ended before the checkpoint was made")? {
            Asked::Made { id, bytes, not_deleted } => {
                return Ok(made(&Kept { id, bytes, not_deleted }));
            }
            Asked::Failed(why) => return Err(why.into()),
            Asked::Waiting => sleep(PAUSE).await,
        }
    }
}

fn made(Kept { id, bytes, not_deleted }: &Kept) -> String {
    if let Some(error) = not_deleted {
        tracing::error!(error, "older checkpoints could not be deleted");
    }
    format!("made checkpoint {id} with {bytes} bytes")
}

impl BackupOptions {
    /// Prints the ID of the checkpoint once it counts.
    pub async fn run(self) -> Result<(), Box<dyn Error>> {
        let Self { data_dir, places, keep } = self;
        let asked = ask(&data_dir, BackupCommand::BackUp).await;
        let request: Option<Request> = asked.map_err(local)?;
        let said = if let Some(request) = request {
            until_made(&data_dir, request).await.map_err(local)?
        } else {
            let places = places.all(&data_dir).await?;
            let open = move || open_existing(&data_dir).map_err(explain);
            let store = Arc::new(spawn_blocking(open).await?.map_err(local)?);
            let kept = try_back_up(&store, &places, keep.backup_keep.into()).await?;
            made(&kept)
        };
        Ok(writeln!(std::io::stdout(), "{said}")?)
    }
}

impl StateOptions {
    /// Prints one line of JSON.
    pub fn run(self) -> Result<(), Failure> {
        let said = ask_server(&self.data_dir, &BackupCommand::State);
        let none = "no server runs on this folder, or it is just starting or stopping";
        Ok(writeln!(std::io::stdout(), "{}", said.ok_or(none)??)?)
    }
}

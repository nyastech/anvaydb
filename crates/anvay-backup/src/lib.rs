//! Copies of a store elsewhere, and what a restore must not bring back. See
//! `docs/decisions/0013-backups-and-restore.md`.

mod checkpoints;
mod code;
mod error;
mod keys_file;
mod ledger;
mod place;
mod publisher;
mod restore;
mod settings;
mod upload;
mod way;

use anvay_storage::StoreError;
pub use checkpoints::{Cover, Kept, back_up, newest_made_at};
pub use code::Code;
pub use error::BackupError;
pub use publisher::{Publisher, Watch, covers};
pub use restore::{Restored, Wanted, restore};
pub use settings::{Keys, Places, SettingsError, Urls};
use tokio::task::spawn_blocking;

/// Runs a call that waits for the disk where it holds up nothing else.
async fn blocking<T: Send + 'static>(
    call: impl FnOnce() -> Result<T, StoreError> + Send + 'static,
) -> Result<T, BackupError> {
    let stopped = StoreError::Inconsistent("a call of the store did not finish");
    Ok(spawn_blocking(call).await.map_err(|_| stopped)??)
}

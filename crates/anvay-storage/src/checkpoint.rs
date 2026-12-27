//! A copy of the database to back up. It shares its files with the database, so making it
//! takes little time and space.

use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError};

use crate::format::{create_private, sync, write};
use crate::{ControlHead, Store, StoreError};

const STAGING: &str = "checkpoint-staging";
/// All that can be in it, also if making it was interrupted.
const STAGED: [&str; 4] = ["FORMAT", "FORMAT.tmp", "db", "db.tmp"];

/// Removes the copy that an earlier process may have left. Fails if it has anything else in
/// it, since then somebody else has made it.
pub fn clear_staging(data_dir: &Path) -> Result<(), StoreError> {
    let entries = match fs::read_dir(data_dir.join(STAGING)) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let name = entry?.file_name();
        if !STAGED.iter().any(|known| name == *known) {
            return Err(StoreError::Inconsistent("checkpoint-staging has files of something else"));
        }
    }
    match fs::remove_dir_all(data_dir.join(STAGING)) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        removed => {
            removed?;
            // Its files can have erased data in them.
            sync(data_dir)
        }
    }
}

/// A copy of the database as it was at one moment. Its files are removed with this value.
/// While they exist, no erasure completes, since they can have the erased data.
#[derive(Debug)]
pub struct Checkpoint {
    data_dir: PathBuf,
    _place: Place,
    /// So that no other store uses the folder before the files are removed.
    _lock: Arc<File>,
    /// The end of the ledger in it.
    pub head: ControlHead,
}

/// The folder for the files, for one checkpoint. It is free again once they are removed.
#[derive(Debug)]
struct Place(Arc<AtomicBool>);

impl Place {
    fn take(staged: &Arc<AtomicBool>) -> Result<Self, StoreError> {
        if staged.swap(true, Ordering::AcqRel) {
            return Err(StoreError::Staged);
        }
        Ok(Self(Arc::clone(staged)))
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Checkpoint {
    /// Every file with its path in a data directory, in order.
    ///
    /// # Errors
    /// Fails if the folder cannot be read.
    pub fn files(&self) -> Result<Vec<(String, PathBuf)>, StoreError> {
        let staging = self.data_dir.join(STAGING);
        let mut files = vec![("FORMAT".to_owned(), staging.join("FORMAT"))];
        for entry in fs::read_dir(staging.join("db"))? {
            let entry = entry?;
            let name = entry.file_name().into_string();
            let name = name.map_err(|_| StoreError::Inconsistent("a file has an unusual name"))?;
            files.push((format!("db/{name}"), entry.path()));
        }
        files.sort_unstable();
        Ok(files)
    }
}

impl Drop for Checkpoint {
    fn drop(&mut self) {
        if let Err(error) = clear_staging(&self.data_dir) {
            tracing::error!(%error, "the files of a checkpoint could not be removed");
        }
    }
}

impl Store {
    /// Copies the database as it is now. There is only one copy at a time. It replaces what is
    /// left of one that could not be removed.
    ///
    /// # Errors
    /// Fails with [`StoreError::Staged`] while there is another one, and if the files cannot be made, or a write is not durable.
    pub fn checkpoint(&self) -> Result<Checkpoint, StoreError> {
        let place = Place::take(&self.staged)?;
        self.while_log_moves(|| {
            let data_dir = self.data_dir();
            clear_staging(data_dir)?;
            // So that hardly anything is left in the log, which is copied with the lock.
            self.empty_logs()?;
            let staging = data_dir.join(STAGING);
            create_private(&staging)?;
            // From here on, dropping it removes the files.
            let mut checkpoint = Checkpoint {
                data_dir: data_dir.to_owned(),
                _place: place,
                _lock: self.lock(),
                head: self.control_head()?,
            };
            let _guard = self.begin()?;
            // The newest log then has a write in it, as each start expects.
            self.commit(self.probe()?)?;
            checkpoint.head = self.control_head()?;
            rocksdb::checkpoint::Checkpoint::new(&self.db)?
                .create_checkpoint_with_log_size(staging.join("db"), u64::MAX)?;
            write(&staging, self.format())?;
            Ok(checkpoint)
        })
    }

    pub(crate) fn has_staging(&self) -> Result<bool, StoreError> {
        Ok(self.data_dir().join(STAGING).try_exists()?)
    }

    pub(crate) fn lock(&self) -> Arc<File> {
        self.files.lock().unwrap_or_else(PoisonError::into_inner).directory.lock()
    }

    fn format(&self) -> crate::format::Format {
        self.files.lock().unwrap_or_else(PoisonError::into_inner).directory.format()
    }
}

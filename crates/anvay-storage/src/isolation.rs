//! A folder that a store is being restored to. No server opens it until all is there.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::format::{create_private, lock, replace, sync, sync_ancestors};
use crate::{Store, StoreError};

/// The details of an import, which a restore never has.
const IMPORT: &str = "import";
const ISOLATED: &str = "ISOLATED";
/// What [`replace`] leaves if it is stopped, such as by a full disk.
const UNFINISHED: &str = "ISOLATED.tmp";

pub fn is_isolated(data_dir: &Path) -> Result<bool, StoreError> {
    Ok(data_dir.join(ISOLATED).try_exists()?)
}

/// Also if it only began to isolate the folder. A server would make a new, empty store there,
/// and nothing would tell that the restore never ended.
pub fn is_being_restored(data_dir: &Path) -> Result<bool, StoreError> {
    Ok(is_isolated(data_dir)? || data_dir.join(UNFINISHED).try_exists()?)
}

#[derive(Serialize, Deserialize)]
struct State {
    checkpoint: Uuid,
    /// Whatever the restore has to know to go on.
    details: String,
    /// Whether all of its files are here.
    copied: bool,
}

/// A folder that is isolated. No other process can use it until its files are complete.
pub struct Isolation {
    path: PathBuf,
    state: State,
    lock: Option<File>,
}

/// Whether nothing is in the folder but what an interrupted restore can leave before
/// it is isolated.
fn is_unused(path: &Path) -> Result<bool, StoreError> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let (name, kind) = (entry.file_name(), entry.metadata()?);
        let is_left = if name == "LOCK" {
            kind.is_file() && kind.len() == 0
        } else {
            // The lock comes first, so this is never alone.
            name == UNFINISHED
                && kind.is_file()
                && path.join("LOCK").try_exists()?
                && is_state(&entry.path())?
        };
        if !is_left {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether this has the start of a [`State`], or as much of it as was written.
fn is_state(path: &Path) -> Result<bool, StoreError> {
    const START: &[u8] = b"{\"checkpoint\":";
    let mut found = Vec::new();
    File::open(path)?.take(START.len() as u64).read_to_end(&mut found)?;
    Ok(START.starts_with(&found))
}

impl Isolation {
    /// Isolates an empty folder, or goes on with one that already is. If the files of
    /// a checkpoint are already in it, it has to be the same one.
    ///
    /// # Errors
    /// Fails without changing anything if there is something else in the folder, or another
    /// process uses it.
    pub fn begin(path: &Path, checkpoint: Uuid, details: String) -> Result<Self, StoreError> {
        let path = std::path::absolute(path)?;
        create_private(&path)?;
        let check = || {
            if is_isolated(&path)? || is_unused(&path)? {
                return Ok(());
            }
            Err(StoreError::Inconsistent("the folder is not empty"))
        };
        check()?;
        let lock = Some(lock(&path)?);
        // Again, since another restore may have ended before the lock.
        check()?;
        let earlier = Self::read(&path)?;
        // Each would remove what the other has left, and no try of that one could go on.
        match earlier.as_ref().map(|state| state.details == IMPORT) {
            Some(true) if details != IMPORT => {
                return Err(StoreError::Inconsistent("an import to this folder has not ended"));
            }
            Some(false) if details == IMPORT => {
                return Err(StoreError::Inconsistent("a restore to this folder has not ended"));
            }
            _ => {}
        }
        if let Some(state) = earlier.filter(|state| state.copied) {
            if state.checkpoint != checkpoint {
                return Err(StoreError::Inconsistent("it has another checkpoint already"));
            }
            return Ok(Self { path, state, lock });
        }
        let state = State { checkpoint, details, copied: false };
        let isolation = Self { path, state, lock };
        isolation.write()?;
        sync_ancestors(&isolation.path)?;
        Ok(isolation)
    }

    /// The checkpoint whose files are all in the folder, if it is isolated and has them, with
    /// the details that it began with.
    ///
    /// # Errors
    /// Fails if the folder cannot be read.
    pub fn copied(path: &Path) -> Result<Option<(Uuid, String)>, StoreError> {
        let copied = Self::read(path)?.filter(|state| state.copied);
        Ok(copied.map(|state| (state.checkpoint, state.details)))
    }

    fn read(path: &Path) -> Result<Option<State>, StoreError> {
        if !is_isolated(path)? {
            return Ok(None);
        }
        let bytes = fs::read(path.join(ISOLATED))?;
        serde_json::from_slice(&bytes).map(Some).map_err(|_| StoreError::Corrupt)
    }

    fn write(&self) -> Result<(), StoreError> {
        let bytes = serde_json::to_vec(&self.state).map_err(|_| StoreError::Corrupt)?;
        replace(&self.path, ISOLATED, &bytes)
    }

    /// Whether the files of the checkpoint still have to be put in the folder. Those of an
    /// earlier try are removed then.
    ///
    /// # Errors
    /// Fails if they cannot be removed.
    pub fn needs_files(&self) -> Result<bool, StoreError> {
        if self.state.copied {
            return Ok(false);
        }
        let database = self.path.join("db");
        if database.try_exists()? {
            fs::remove_dir_all(&database)?;
        }
        if self.path.join("FORMAT").try_exists()? {
            fs::remove_file(self.path.join("FORMAT"))?;
        }
        create_private(&database)?;
        Ok(true)
    }

    /// Isolates a folder for a new store, without what an earlier import has left. Until
    /// [`Self::end`], a further try starts anew too.
    ///
    /// # Errors
    /// Fails like [`Self::begin`], also for the folder of an unfinished restore, or if what is
    /// there cannot be removed.
    pub fn begin_import(path: &Path) -> Result<Self, StoreError> {
        let mut isolation = Self::begin(path, Uuid::now_v7(), IMPORT.to_owned())?;
        if isolation.needs_files()? {
            fs::remove_dir(isolation.path.join("db"))?;
            sync(&isolation.path)?;
            isolation.lock = None;
            return Ok(isolation);
        }
        Err(StoreError::Inconsistent("a restore to this folder has not ended"))
    }

    /// Notes that all files are there and synced, and lets a store be opened with them.
    ///
    /// # Errors
    /// Fails if that is not durable.
    pub fn has_files(&mut self) -> Result<(), StoreError> {
        if !self.state.copied {
            sync(&self.path.join("db"))?;
            sync(&self.path)?;
            self.state.copied = true;
            self.write()?;
        }
        self.lock = None;
        Ok(())
    }

    /// Closes the store, and lets servers open it. Until then no other process can use it, such
    /// as another restore, which would go on without the isolation.
    ///
    /// # Errors
    /// Fails if this is not durable.
    pub fn end(self, store: Store) -> Result<(), StoreError> {
        let _lock = store.lock();
        drop(store);
        fs::remove_file(self.path.join(ISOLATED))?;
        sync(&self.path)
    }
}

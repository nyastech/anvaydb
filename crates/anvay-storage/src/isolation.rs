//! A folder that a store is being restored to. No server opens it until all is there.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::StoreError;
use crate::format::{create_private, lock, sync, sync_ancestors};

const ISOLATED: &str = "ISOLATED";

pub fn is_isolated(data_dir: &Path) -> Result<bool, StoreError> {
    Ok(data_dir.join(ISOLATED).try_exists()?)
}

#[derive(Serialize, Deserialize)]
struct State {
    checkpoint: Uuid,
    /// Whatever the restore has to know to go on.
    details: String,
    /// Whether all of its files are here.
    copied: bool,
}

/// A folder that is isolated.
pub struct Isolation {
    path: PathBuf,
    state: State,
}

impl Isolation {
    /// Isolates an empty folder, or goes on with one that already is. If the files of
    /// a checkpoint are already in it, it has to be the same one.
    ///
    /// # Errors
    /// Fails without changing anything if there is something else in the folder.
    pub fn begin(path: &Path, checkpoint: Uuid, details: String) -> Result<Self, StoreError> {
        let path = std::path::absolute(path)?;
        if let Some(state) = Self::read(&path)?.filter(|state| state.copied) {
            if state.checkpoint != checkpoint {
                return Err(StoreError::Inconsistent("it has another checkpoint already"));
            }
            return Ok(Self { path, state });
        }
        create_private(&path)?;
        if !is_isolated(&path)? {
            // What is left when writing the file was interrupted.
            let other =
                |entry: &fs::DirEntry| entry.file_name() != format!("{ISOLATED}.tmp").as_str();
            for entry in fs::read_dir(&path)? {
                if other(&entry?) {
                    return Err(StoreError::Inconsistent("the folder is not empty"));
                }
            }
        }
        let isolation = Self { path, state: State { checkpoint, details, copied: false } };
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
        let temporary = self.path.join(format!("{ISOLATED}.tmp"));
        let mut file = File::create(&temporary)?;
        file.write_all(&serde_json::to_vec(&self.state).map_err(|_| StoreError::Corrupt)?)?;
        file.sync_all()?;
        fs::rename(temporary, self.path.join(ISOLATED))?;
        sync(&self.path)
    }

    /// Puts the files of the checkpoint in the folder, unless they are there. `copy` gets
    /// the folder, without any files from an earlier try, and must sync what it writes.
    ///
    /// # Errors
    /// Fails if another process uses the folder, or with the error of `copy`.
    pub fn copy_once<E: From<StoreError>>(
        &mut self, copy: impl FnOnce(&Path) -> Result<(), E>,
    ) -> Result<(), E> {
        if self.state.copied {
            return Ok(());
        }
        let _lock = lock(&self.path)?;
        let database = self.path.join("db");
        let clear = || -> Result<(), StoreError> {
            if database.try_exists()? {
                fs::remove_dir_all(&database)?;
            }
            if self.path.join("FORMAT").try_exists()? {
                fs::remove_file(self.path.join("FORMAT"))?;
            }
            create_private(&database)
        };
        clear()?;
        copy(&self.path)?;
        sync(&database)?;
        sync(&self.path)?;
        self.state.copied = true;
        Ok(self.write()?)
    }

    /// Lets servers open the store. Close it first.
    ///
    /// # Errors
    /// Fails if this is not durable.
    pub fn end(self) -> Result<(), StoreError> {
        fs::remove_file(self.path.join(ISOLATED))?;
        sync(&self.path)
    }
}

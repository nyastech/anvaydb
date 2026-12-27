//! The data directory's lock and `FORMAT` file. Both are checked before `RocksDB`
//! opens, so an unsupported store is refused without changing its files.

use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::StoreError;
use crate::isolation::{is_being_restored, is_isolated};
use crate::wal::LiveLog;

pub const FORMAT_VERSION: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Format {
    pub version: u32,
    pub store_id: Uuid,
    /// False until the database first opens completely. No write can have been
    /// acknowledged before then, so only then may the database be created.
    pub initialized: bool,
    /// The newest write-ahead log that holds an acknowledged write. `RocksDB`
    /// does not notice when the log it was writing to disappears.
    pub newest_log: u64,
    /// The last log that a repair left empty, so that a start after another crash
    /// does not take it for one that lost its writes. Older builds do not write it.
    #[serde(default)]
    pub emptied_log: u64,
}

/// A data directory that this process owns until the value is dropped.
pub struct DataDir {
    path: PathBuf,
    format: Format,
    /// Shared with a checkpoint, whose files are in the directory too.
    lock: Arc<File>,
}

impl DataDir {
    pub fn lock(&self) -> Arc<File> {
        Arc::clone(&self.lock)
    }

    /// Locks the directory, then reads its format or creates a new one. One that is being
    /// restored is opened only with `isolated`.
    pub fn open(path: &Path, isolated: bool) -> Result<Self, StoreError> {
        let path = &std::path::absolute(path)?;
        let check = || {
            if !isolated && is_being_restored(path)? {
                return Err(StoreError::Isolated);
            }
            if isolated && !is_isolated(path)? {
                return Err(StoreError::Inconsistent("it is not being restored"));
            }
            Ok(())
        };
        check()?;
        let file = path.join("FORMAT");
        if file.try_exists()? {
            // Refuses an unsupported store before the lock file is created. The
            // format is read again below, once no other process can change it.
            read(&file)?;
        }
        create_private(path)?;
        let lock = lock(path)?;
        // Again, since it may have changed before the lock.
        check()?;
        let format = if file.try_exists()? {
            read(&file)?
        } else if path.join("db").try_exists()? {
            return Err(StoreError::Inconsistent("database exists without a FORMAT file"));
        } else {
            let format = Format {
                version: FORMAT_VERSION,
                store_id: Uuid::now_v7(),
                initialized: false,
                newest_log: 0,
                emptied_log: 0,
            };
            write(path, format)?;
            format
        };
        // An earlier start may have crashed after making a change but before
        // syncing it, so finish that before anything can be acknowledged.
        sync(path)?;
        if !format.initialized {
            sync_ancestors(path)?;
        }
        Ok(Self { path: path.to_owned(), format, lock: Arc::new(lock) })
    }

    pub const fn format(&self) -> Format {
        self.format
    }

    pub fn database(&self) -> PathBuf {
        self.path.join("db")
    }

    /// Records that the database exists and must never be created again.
    pub fn mark_initialized(&mut self) -> Result<(), StoreError> {
        self.update(Format { initialized: true, ..self.format })
    }

    /// Records which log holds the write just made. Call it before
    /// acknowledging the write.
    pub fn record_write(&mut self, log: &mut LiveLog) -> Result<(), StoreError> {
        let newest_log = log.follow(&self.database())?;
        self.update(Format { newest_log, ..self.format })
    }

    /// Records that a repair is about to empty this log. `newest_log` stays, since
    /// no older log may be damaged either.
    ///
    /// One number is enough, and it never has to be cleared: `RocksDB` does not use the
    /// number of a log again, and an emptied log is gone, durably, before the next
    /// write. Check both again when changing the recovery mode or updating `RocksDB`.
    pub fn record_emptied(&mut self, number: u64) -> Result<(), StoreError> {
        self.update(Format { emptied_log: number, ..self.format })
    }

    fn update(&mut self, format: Format) -> Result<(), StoreError> {
        if format != self.format {
            write(&self.path, format)?;
            self.format = format;
        }
        Ok(())
    }
}

/// Makes this process the only one that uses the directory, until the file is dropped.
pub fn lock(path: &Path) -> Result<File, StoreError> {
    let file =
        OpenOptions::new().create(true).truncate(false).write(true).open(path.join("LOCK"))?;
    file.try_lock().map_err(|error| match error {
        TryLockError::WouldBlock => StoreError::Locked,
        TryLockError::Error(error) => StoreError::Io(error),
    })?;
    Ok(file)
}

/// Creates any missing folders so that only this user can open them.
///
/// # Errors
/// Fails if a folder cannot be created.
pub fn create_private(path: &Path) -> Result<(), StoreError> {
    Ok(DirBuilder::new().recursive(true).mode(0o700).create(path)?)
}

fn read(file: &Path) -> Result<Format, StoreError> {
    #[derive(Deserialize)]
    struct Version {
        version: u32,
    }
    let bytes = fs::read(file)?;
    // Read alone first: other fields may differ in a newer format.
    let Version { version } = serde_json::from_slice(&bytes).map_err(|_| StoreError::Corrupt)?;
    if version != FORMAT_VERSION {
        return Err(StoreError::UnsupportedFormat { found: version, supported: FORMAT_VERSION });
    }
    serde_json::from_slice(&bytes).map_err(|_| StoreError::Corrupt)
}

pub fn write(directory: &Path, format: Format) -> Result<(), StoreError> {
    let bytes = serde_json::to_vec(&format).map_err(|_| StoreError::Corrupt)?;
    replace(directory, "FORMAT", &bytes)
}

/// Replaces a file at once, so that a crash leaves the old or the new one.
pub fn replace(directory: &Path, name: &str, bytes: &[u8]) -> Result<(), StoreError> {
    let temporary = directory.join(format!("{name}.tmp"));
    // What a crash has left. If it is a link, only that goes, and not what it leads to.
    match fs::remove_file(&temporary) {
        Err(error) if error.kind() != ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    let mut file = File::create_new(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(temporary, directory.join(name))?;
    sync(directory)
}

pub fn sync(directory: &Path) -> Result<(), StoreError> {
    Ok(File::open(directory)?.sync_all()?)
}

/// Syncs every folder above `path`. Without that, a power loss could remove a
/// new folder along with everything synced inside it. Which ones an interrupted
/// start created is unknown, so none can be skipped.
///
/// # Errors
/// Fails if one cannot be synced.
pub fn sync_ancestors(path: &Path) -> Result<(), StoreError> {
    for folder in path.ancestors().skip(1) {
        match sync(folder) {
            // A folder this user cannot read, such as another user's home, was
            // set up by someone else.
            Err(StoreError::Io(error)) if error.kind() == ErrorKind::PermissionDenied => {}
            result => result?,
        }
    }
    Ok(())
}

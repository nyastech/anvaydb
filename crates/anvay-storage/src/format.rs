//! The `FORMAT` file is read before `RocksDB` opens, so an unsupported store is
//! refused without touching any of its files.

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::StoreError;

pub const FORMAT_VERSION: u32 = 1;
const FILE: &str = "FORMAT";

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Format {
    pub version: u32,
    pub store_id: Uuid,
}

/// Returns the existing format, or creates one in an empty data directory.
pub fn check_or_create(data_dir: &Path) -> Result<Format, StoreError> {
    let path = data_dir.join(FILE);
    if path.try_exists()? {
        let format: Format =
            serde_json::from_slice(&fs::read(path)?).map_err(|_| StoreError::Corrupt)?;
        if format.version != FORMAT_VERSION {
            return Err(StoreError::UnsupportedFormat {
                found: format.version,
                supported: FORMAT_VERSION,
            });
        }
        return Ok(format);
    }
    if data_dir.join("db").try_exists()? {
        return Err(StoreError::Inconsistent("database exists without a FORMAT file"));
    }
    fs::create_dir_all(data_dir)?;
    let format = Format { version: FORMAT_VERSION, store_id: Uuid::now_v7() };
    let temporary = data_dir.join("FORMAT.tmp");
    let mut file = File::create(&temporary)?;
    file.write_all(&serde_json::to_vec(&format).map_err(|_| StoreError::Corrupt)?)?;
    file.sync_all()?;
    fs::rename(temporary, path)?;
    File::open(data_dir)?.sync_all()?;
    Ok(format)
}

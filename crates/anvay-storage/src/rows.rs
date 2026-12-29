//! Reading the entries of the database that share a prefix.

use serde::de::DeserializeOwned;

use crate::StoreError;
use crate::records::decode;

/// A raw key and its decoded record.
pub type Row<T> = (Box<[u8]>, T);

pub type Entry = Result<(Box<[u8]>, Box<[u8]>), rocksdb::Error>;

/// Decodes the entries from the first one on, as long as they have this prefix.
pub fn rows<T: DeserializeOwned>(
    entries: impl Iterator<Item = Entry>, prefix: &[u8],
) -> Result<Vec<Row<T>>, StoreError> {
    let mut found = Vec::new();
    for entry in entries {
        let (key, value) = entry?;
        if !key.starts_with(prefix) {
            break;
        }
        found.push((key, decode(&value)?));
    }
    Ok(found)
}

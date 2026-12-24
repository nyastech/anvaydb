use std::io;
use std::path::Path;
use std::sync::Arc;

use tantivy::directory::error::{DeleteError, LockError, OpenReadError, OpenWriteError};
use tantivy::directory::{
    Directory, DirectoryLock, FileHandle, Lock, MmapDirectory, WatchCallback, WatchHandle, WritePtr,
};

const CHECKSUM_BYTES: usize = 4;

/// Tantivy adds a checksum to its data files, but not to the small ones that
/// say which data files count and what they cover. Those are written in one
/// atomic step, so this adds a checksum in that same step.
#[derive(Debug, Clone)]
pub struct Sealed(pub MmapDirectory);

impl Directory for Sealed {
    fn atomic_write(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        self.0.atomic_write(path, &[data, &crc32c::crc32c(data).to_be_bytes()].concat())
    }

    fn atomic_read(&self, path: &Path) -> Result<Vec<u8>, OpenReadError> {
        let mut bytes = self.0.atomic_read(path)?;
        let data = bytes
            .split_last_chunk::<CHECKSUM_BYTES>()
            .filter(|(data, sum)| crc32c::crc32c(data).to_be_bytes() == **sum)
            .map(|(data, _)| data.len());
        let length = data.ok_or_else(|| {
            let error = io::Error::new(io::ErrorKind::InvalidData, "the checksum does not match");
            OpenReadError::wrap_io_error(error, path.to_path_buf())
        })?;
        bytes.truncate(length);
        Ok(bytes)
    }

    fn get_file_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>, OpenReadError> {
        self.0.get_file_handle(path)
    }

    fn delete(&self, path: &Path) -> Result<(), DeleteError> {
        self.0.delete(path)
    }

    fn exists(&self, path: &Path) -> Result<bool, OpenReadError> {
        self.0.exists(path)
    }

    fn open_write(&self, path: &Path) -> Result<WritePtr, OpenWriteError> {
        self.0.open_write(path)
    }

    fn sync_directory(&self) -> io::Result<()> {
        self.0.sync_directory()
    }

    fn acquire_lock(&self, lock: &Lock) -> Result<DirectoryLock, LockError> {
        self.0.acquire_lock(lock)
    }

    fn watch(&self, callback: WatchCallback) -> tantivy::Result<WatchHandle> {
        self.0.watch(callback)
    }
}

//! How a file gets to a place, in parts.

use std::path::Path as FilePath;

use object_store::{Error, MultipartUpload, ObjectStoreExt};
use tokio::fs::File;
use tokio::io::AsyncReadExt;
use tokio::runtime::Handle;
use tokio::task::{JoinError, JoinSet, spawn_blocking};
use tokio::time::timeout;

use crate::BackupError;
use crate::place::{OPEN, Place, Sum, Summing};

const PART: u64 = 8 * 1024 * 1024;
/// How many parts S3 takes for one file.
const MOST_PARTS: u64 = 10_000;
/// Parts of one file that are sent at once.
const PARTS: usize = 2;

/// How much of a file with this many bytes to send at once.
const fn part_size(file: u64) -> u64 {
    let least = file.div_ceil(MOST_PARTS);
    if least > PART { least } else { PART }
}

impl Place {
    /// Copies a file there.
    pub async fn upload(&self, key: &str, from: &FilePath) -> Result<Sum, BackupError> {
        let (store, prefix) = self.open(Some(key)).await?;
        let file = File::open(from).await?;
        let to = Self::at(&prefix, key);
        let started = async move { store.put_multipart(&to).await };
        let upload = if self.is_folder() {
            // This opens the file right here. A disk that hangs must hold up nothing else, and
            // so not the look for a server that has taken over.
            let runtime = Handle::current();
            let upload = self.within(spawn_blocking(move || runtime.block_on(started))).await?;
            upload.map_err(|_| self.unexpected("an upload did not begin"))?
        } else {
            self.within(started).await?
        };
        let mut upload = Unfinished(Some(upload.map_err(|error| self.failed(&error))?));
        let sent = self.send(file, &mut upload).await;
        if sent.is_err()
            && let Some(mut upload) = upload.0.take()
        {
            abort(&mut *upload).await;
        }
        upload.0 = None;
        sent
    }

    async fn send(&self, mut file: File, upload: &mut Unfinished) -> Result<Sum, BackupError> {
        let Some(upload) = &mut upload.0 else { return Err(self.unexpected("nothing to send")) };
        let (mut sum, mut sending) = (Summing::new(), JoinSet::new());
        let size = part_size(file.metadata().await?.len());
        loop {
            let mut part = Vec::new();
            (&mut file).take(size).read_to_end(&mut part).await?;
            if part.is_empty() {
                break;
            }
            sum.add(&part);
            if sending.len() >= PARTS {
                self.sent(self.within(sending.join_next()).await?)?;
            }
            sending.spawn(upload.put_part(part.into()));
        }
        while let Some(done) = self.within(sending.join_next()).await? {
            self.sent(Some(done))?;
        }
        self.within(upload.complete()).await?.map_err(|error| self.failed(&error))?;
        Ok(sum.sum())
    }

    fn sent(&self, part: Option<Result<Result<(), Error>, JoinError>>) -> Result<(), BackupError> {
        match part {
            Some(Ok(sent)) => sent.map_err(|error| self.failed(&error)),
            Some(Err(_)) => Err(self.unexpected("a part was not sent to its end")),
            None => Ok(()),
        }
    }
}

/// A service keeps the parts of an upload, with all that is in them, until it is told that
/// the rest will not come. No list of objects has them.
struct Unfinished(Option<Box<dyn MultipartUpload>>);

impl Drop for Unfinished {
    /// For one that is cut off. If the server stops, there may be no time left for it.
    fn drop(&mut self) {
        if let (Some(mut upload), Ok(runtime)) = (self.0.take(), Handle::try_current()) {
            runtime.spawn(async move { abort(&mut *upload).await });
        }
    }
}

async fn abort(upload: &mut dyn MultipartUpload) {
    // The error itself could have a key in it.
    if !matches!(timeout(OPEN, upload.abort()).await, Ok(Ok(()))) {
        tracing::warn!("the parts of an unfinished upload could not be removed");
    }
}

#[cfg(test)]
mod tests {
    use super::{MOST_PARTS, PART, part_size};

    #[test]
    fn v10b_18_no_file_needs_more_parts_than_s3_takes() {
        assert_eq!(part_size(0), PART);
        for file in [MOST_PARTS * PART, MOST_PARTS * PART + 1, 5 << 40] {
            assert!(file.div_ceil(part_size(file)) <= MOST_PARTS);
        }
    }
}

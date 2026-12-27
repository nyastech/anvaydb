//! One place outside the store. Everything in it is created once and never replaced.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::fs::{DirBuilder, Permissions};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path as FilePath, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::TryStreamExt;
use object_store::aws::{AmazonS3, AmazonS3Builder};
use object_store::local::LocalFileSystem;
use object_store::path::Path;
use object_store::{
    BackoffConfig, ClientOptions, Error, MultipartUpload, ObjectStore, ObjectStoreExt, PutMode,
    RetryConfig,
};
use sha2::{Digest, Sha256};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::runtime::Handle;
use tokio::sync::Semaphore;
use tokio::task::{JoinError, JoinSet, spawn_blocking};
use tokio::time::timeout;
use url::{Host, Url};

use crate::BackupError;
use crate::settings::{Keys, SettingsError, nested, real};

const CONNECT: Duration = Duration::from_secs(5);
/// How long nothing may arrive. A large file as a whole can take longer.
const SILENCE: Duration = Duration::from_secs(60);
const RETRYING: Duration = Duration::from_secs(180);
/// How long a folder may take to answer, as on a disk of another machine.
const OPEN: Duration = Duration::from_secs(10);
/// How long one step may take after that, such as a part of a file or completing it. While
/// one hangs, the staged files of a checkpoint keep every erasure from being complete.
const STEP: Duration = Duration::from_secs(600);
/// Calls that may wait for that at once.
const OPENING: usize = 4;
const RETRIES: usize = 2;
const PART: u64 = 8 * 1024 * 1024;
/// How many parts S3 takes for one file.
const MOST_PARTS: u64 = 10_000;
/// Parts of one file that are sent at once.
const PARTS: usize = 2;

enum Location {
    Folder {
        folder: PathBuf,
        /// Held by each call that opens it.
        opening: Arc<Semaphore>,
    },
    Bucket {
        bucket: String,
        prefix: Path,
        client: Arc<AmazonS3>,
    },
}

pub struct Place {
    name: &'static str,
    location: Location,
    /// What no message may have in it.
    secrets: Vec<String>,
}

/// The size and hash of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sum {
    pub size: u64,
    pub sha256: String,
}

pub struct Summing {
    size: u64,
    hash: Sha256,
}

impl Summing {
    pub fn new() -> Self {
        Self { size: 0, hash: Sha256::new() }
    }

    pub fn add(&mut self, bytes: &[u8]) {
        self.size += bytes.len() as u64;
        self.hash.update(bytes);
    }

    pub fn sum(self) -> Sum {
        let sha256 = self.hash.finalize().iter().fold(String::new(), |mut text, byte| {
            // Writing to a string cannot fail.
            let _ = write!(text, "{byte:02x}");
            text
        });
        Sum { size: self.size, sha256 }
    }
}

/// How much of a file with this many bytes to send at once.
const fn part_size(file: u64) -> u64 {
    let least = file.div_ceil(MOST_PARTS);
    if least > PART { least } else { PART }
}

/// Makes a folder that only this user can use, also if it is there already, as when it was
/// copied to another disk.
fn make_private(place: &FilePath, folder: &FilePath) -> std::io::Result<()> {
    match DirBuilder::new().mode(0o700).create(folder) {
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            let mode = std::fs::metadata(folder)?.permissions().mode();
            if mode & 0o077 != 0 {
                std::fs::set_permissions(folder, Permissions::from_mode(mode & 0o700))?;
            }
        }
        made => made?,
    }
    // Always, since a crash can have come between the two.
    std::fs::File::open(place)?.sync_all()
}

/// Whether nobody else on the network can read what is sent there.
fn is_private(endpoint: &Url) -> bool {
    let local = match endpoint.host() {
        Some(Host::Domain(name)) => name == "localhost",
        Some(Host::Ipv4(address)) => address.is_loopback(),
        Some(Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    };
    endpoint.scheme() == "https" || endpoint.scheme() == "http" && local
}

fn client(name: &'static str, bucket: &str, keys: Keys) -> Result<AmazonS3, SettingsError> {
    // Never those of the machine, which all three places would share.
    let (Some(id), Some(secret), Some(region)) = (keys.id, keys.secret, keys.region) else {
        return Err(SettingsError::Keys(name));
    };
    let options = ClientOptions::new()
        .with_connect_timeout(CONNECT)
        .with_timeout_disabled()
        .with_read_timeout(SILENCE);
    let retry = RetryConfig {
        backoff: BackoffConfig::default(),
        max_retries: RETRIES,
        retry_timeout: RETRYING,
    };
    let mut builder = AmazonS3Builder::new()
        .with_bucket_name(bucket)
        .with_access_key_id(id)
        .with_secret_access_key(secret)
        .with_region(region)
        .with_retry(retry)
        .with_disable_bulk_delete(true);
    if let Some(token) = keys.token {
        builder = builder.with_token(token);
    }
    let mut plain = false;
    if let Some(endpoint) = keys.endpoint {
        let url = Url::parse(&endpoint).map_err(|_| SettingsError::Client(name))?;
        if !url.username().is_empty() || url.password().is_some() {
            return Err(SettingsError::Client(name));
        }
        if !is_private(&url) {
            return Err(SettingsError::Plain(name));
        }
        plain = url.scheme() == "http";
        builder = builder.with_endpoint(endpoint);
    }
    let builder = builder.with_client_options(options.with_allow_http(plain));
    builder.build().map_err(|_| SettingsError::Client(name))
}

impl Place {
    pub fn new(name: &'static str, url: &str, keys: Keys) -> Result<Self, SettingsError> {
        let wrong = SettingsError::Address(name);
        if let Some(path) = url.strip_prefix("file://") {
            let path = PathBuf::from(path);
            if !path.is_absolute() || path.parent().is_none() {
                return Err(wrong);
            }
            let opening = Arc::new(Semaphore::new(OPENING));
            let location = Location::Folder { folder: path, opening };
            return Ok(Self { name, location, secrets: Vec::new() });
        }
        let Some(path) = url.strip_prefix("s3://") else { return Err(wrong) };
        let (bucket, prefix) = path.split_once('/').unwrap_or((path, ""));
        let known = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.');
        if bucket.is_empty() || !bucket.bytes().all(known) {
            return Err(wrong);
        }
        let prefix = Path::parse(prefix.trim_end_matches('/')).map_err(|_| wrong)?;
        let secrets =
            [&keys.id, &keys.secret, &keys.token].into_iter().flatten().cloned().collect();
        let client = Arc::new(client(name, bucket, keys)?);
        let bucket = bucket.to_owned();
        Ok(Self { name, location: Location::Bucket { bucket, prefix, client }, secrets })
    }

    pub const fn name(&self) -> &'static str {
        self.name
    }

    pub fn folder(&self) -> Option<&FilePath> {
        match &self.location {
            Location::Folder { folder, .. } => Some(folder),
            Location::Bucket { .. } => None,
        }
    }

    pub fn overlaps(&self, other: &Self) -> bool {
        match (&self.location, &other.location) {
            (Location::Folder { folder: a, .. }, Location::Folder { folder: b, .. }) => {
                nested(&real(a), &real(b))
            }
            (
                Location::Bucket { bucket: a, prefix: from, .. },
                Location::Bucket { bucket: b, prefix: other_from, .. },
            ) => {
                let inside = |a: &Path, b: &Path| a.prefix_match(b).is_some();
                // One service can have several addresses, so those are not compared.
                a == b && (inside(from, other_from) || inside(other_from, from))
            }
            _ => false,
        }
    }

    /// Services repeat keys in some of their answers.
    fn failed(&self, error: &Error) -> BackupError {
        let secrets = self.secrets.iter().filter(|secret| !secret.is_empty());
        let why = secrets.fold(error.to_string(), |why, secret| why.replace(secret, "[hidden]"));
        BackupError::Place { place: self.name, why }
    }

    pub fn unexpected(&self, what: impl Into<String>) -> BackupError {
        BackupError::Unexpected { place: self.name, what: what.into() }
    }

    /// The store, and where in it everything is. A folder must exist: if it is where a disk
    /// belongs that is not mounted, creating it would write to the wrong disk. What is put
    /// in it under `new` is only for this user.
    async fn open(&self, new: Option<&str>) -> Result<(Arc<dyn ObjectStore>, Path), BackupError> {
        let (folder, opening) = match &self.location {
            Location::Folder { folder, opening } => (folder.clone(), Arc::clone(opening)),
            Location::Bucket { prefix, client, .. } => {
                return Ok((Arc::<AmazonS3>::clone(client), prefix.clone()));
            }
        };
        let new = new.and_then(|key| key.split('/').next()).map(|name| folder.join(name));
        let open = async {
            // A disk that hangs keeps this place, and so not one thread for each try.
            let place = opening.acquire_owned().await.ok()?;
            let opened = spawn_blocking(move || {
                let _place = place;
                let store = LocalFileSystem::new_with_prefix(&folder)?.with_fsync(true);
                if let Some(new) = new {
                    make_private(&folder, &new).map_err(|error| Error::Generic {
                        store: "folder",
                        source: Box::new(error),
                    })?;
                }
                Ok(store)
            });
            opened.await.ok()
        };
        let opened = timeout(OPEN, open).await.ok().flatten().ok_or_else(|| self.silent())?;
        let opened = opened.map_err(|error| self.failed(&error))?;
        Ok((Arc::new(opened), Path::default()))
    }

    fn at(prefix: &Path, key: &str) -> Path {
        prefix.parts().chain(Path::from(key).parts()).collect()
    }

    async fn within<T>(&self, step: impl Future<Output = T>) -> Result<T, BackupError> {
        timeout(STEP, step).await.map_err(|_| self.silent())
    }

    fn silent(&self) -> BackupError {
        BackupError::Place { place: self.name, why: "it does not answer".to_owned() }
    }

    /// Stores something new. If the key is taken already, returns what is there.
    pub async fn create(&self, key: &str, bytes: Bytes) -> Result<Option<Bytes>, BackupError> {
        let (store, prefix) = self.open(Some(key)).await?;
        let path = Self::at(&prefix, key);
        let put = store.put_opts(&path, bytes.into(), PutMode::Create.into());
        match self.within(put).await? {
            Ok(_) => Ok(None),
            Err(Error::AlreadyExists { .. }) => {
                let there = self.read(key).await?;
                there.map(Some).ok_or_else(|| self.unexpected(format!("{key} is gone again")))
            }
            Err(error) => Err(self.failed(&error)),
        }
    }

    pub async fn read(&self, key: &str) -> Result<Option<Bytes>, BackupError> {
        let (store, prefix) = self.open(None).await?;
        let read = async { store.get(&Self::at(&prefix, key)).await?.bytes().await };
        match self.within(read).await? {
            Ok(bytes) => Ok(Some(bytes)),
            Err(Error::NotFound { .. }) => Ok(None),
            Err(error) => Err(self.failed(&error)),
        }
    }

    /// Every key under this one, or all, in order.
    pub async fn list(&self, under: &str) -> Result<Vec<String>, BackupError> {
        Ok(self.sizes(under, under).await?.into_keys().collect())
    }

    /// Every key under this one that comes after another, in order.
    pub async fn list_after(&self, under: &str, key: &str) -> Result<Vec<String>, BackupError> {
        Ok(self.sizes(under, key).await?.into_keys().collect())
    }

    /// The same, with how many bytes each has.
    pub async fn sizes(
        &self, under: &str, key: &str,
    ) -> Result<BTreeMap<String, u64>, BackupError> {
        let (store, prefix) = self.open(None).await?;
        let (under, after) = (Self::at(&prefix, under), Self::at(&prefix, key));
        let found = store.list_with_offset(Some(&under), &after).map_ok(|object| {
            let parts = object.location.parts().skip(prefix.parts().count());
            (parts.collect::<Path>().to_string(), object.size)
        });
        self.within(found.try_collect()).await?.map_err(|error| self.failed(&error))
    }

    pub async fn has(&self, key: &str) -> Result<bool, BackupError> {
        let (store, prefix) = self.open(None).await?;
        match self.within(store.head(&Self::at(&prefix, key))).await? {
            Ok(_) => Ok(true),
            Err(Error::NotFound { .. }) => Ok(false),
            Err(error) => Err(self.failed(&error)),
        }
    }

    pub async fn delete(&self, key: &str) -> Result<(), BackupError> {
        let (store, prefix) = self.open(None).await?;
        match self.within(store.delete(&Self::at(&prefix, key))).await? {
            Err(Error::NotFound { .. }) | Ok(()) => Ok(()),
            Err(error) => Err(self.failed(&error)),
        }
    }

    /// The names of what is directly under this key.
    pub async fn names(&self, under: &str) -> Result<BTreeSet<String>, BackupError> {
        let mut names = BTreeSet::new();
        if let Location::Folder { folder, .. } = &self.location {
            let mut entries = match self.within(tokio::fs::read_dir(folder.join(under))).await? {
                Err(error) if error.kind() == ErrorKind::NotFound => return Ok(names),
                entries => entries?,
            };
            while let Some(entry) = self.within(entries.next_entry()).await?? {
                names.extend(entry.file_name().into_string());
            }
            return Ok(names);
        }
        for key in self.list(under).await? {
            let name = key
                .strip_prefix(under)
                .and_then(|rest| rest.trim_start_matches('/').split('/').next());
            names.extend(name.map(str::to_owned));
        }
        Ok(names)
    }

    /// Deletes all under this key, with what is left of copies that were interrupted.
    pub async fn delete_all(&self, under: &str) -> Result<(), BackupError> {
        if let Location::Folder { folder, .. } = &self.location {
            // The list leaves out files that were not completed, and they can have anything.
            return match self.within(tokio::fs::remove_dir_all(folder.join(under))).await? {
                Err(error) if error.kind() != ErrorKind::NotFound => Err(error.into()),
                _ => Ok(()),
            };
        }
        for key in self.list(under).await? {
            self.delete(&key).await?;
        }
        Ok(())
    }

    /// Copies a file there.
    pub async fn upload(&self, key: &str, from: &FilePath) -> Result<Sum, BackupError> {
        let (store, prefix) = self.open(Some(key)).await?;
        let file = File::open(from).await?;
        let to = Self::at(&prefix, key);
        let upload = self.within(store.put_multipart(&to)).await?;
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

    /// Reads a file from there, and writes it to `to` if that is given, which is synced.
    pub async fn download(&self, key: &str, to: Option<&FilePath>) -> Result<Sum, BackupError> {
        let (store, prefix) = self.open(None).await?;
        let from = Self::at(&prefix, key);
        let got = self.within(store.get(&from)).await?;
        let mut parts = got.map_err(|error| self.failed(&error))?.into_stream();
        let mut file = match to {
            Some(to) => Some(File::create_new(to).await?),
            None => None,
        };
        let mut sum = Summing::new();
        while let Some(bytes) =
            self.within(parts.try_next()).await?.map_err(|error| self.failed(&error))?
        {
            sum.add(&bytes);
            if let Some(file) = &mut file {
                file.write_all(&bytes).await?;
            }
        }
        if let Some(mut file) = file {
            file.flush().await?;
            file.sync_all().await?;
        }
        Ok(sum.sum())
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

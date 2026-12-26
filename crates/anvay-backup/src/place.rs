//! One place outside the store. Everything in it is created once and never replaced.

use std::collections::BTreeSet;
use std::fmt::Write;
use std::io::ErrorKind;
use std::path::{Path as FilePath, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::TryStreamExt;
use object_store::aws::{AmazonS3, AmazonS3Builder};
use object_store::local::LocalFileSystem;
use object_store::path::Path;
use object_store::{
    BackoffConfig, ClientOptions, Error, ObjectStore, ObjectStoreExt, PutMode, RetryConfig,
    WriteMultipart,
};
use sha2::{Digest, Sha256};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::BackupError;
use crate::settings::{Keys, SettingsError, nested, real};

const CONNECT: Duration = Duration::from_secs(5);
/// For one request, which moves at most one part of a file.
const REQUEST: Duration = Duration::from_secs(60);
const RETRIES: usize = 2;
const PART: usize = 8 * 1024 * 1024;
/// Parts of one file that are sent at once.
const PARTS: usize = 2;
const READ: usize = 256 * 1024;

enum Location {
    Folder(PathBuf),
    Bucket { service: String, bucket: String, prefix: Path, client: Arc<AmazonS3> },
}

pub struct Place {
    name: &'static str,
    location: Location,
}

/// The size and hash of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sum {
    pub size: u64,
    pub sha256: String,
}

struct Summing {
    size: u64,
    hash: Sha256,
}

impl Summing {
    fn new() -> Self {
        Self { size: 0, hash: Sha256::new() }
    }

    fn add(&mut self, bytes: &[u8]) {
        self.size += bytes.len() as u64;
        self.hash.update(bytes);
    }

    fn sum(self) -> Sum {
        let sha256 = self.hash.finalize().iter().fold(String::new(), |mut text, byte| {
            // Writing to a string cannot fail.
            let _ = write!(text, "{byte:02x}");
            text
        });
        Sum { size: self.size, sha256 }
    }
}

/// Whether nobody else on the network can read what is sent there.
fn is_private(endpoint: &str) -> bool {
    let Some(rest) = endpoint.strip_prefix("http://") else {
        return endpoint.starts_with("https://");
    };
    let host = rest.split('/').next().unwrap_or_default();
    let host = host.rsplit_once(':').map_or(host, |(host, _)| host);
    let address = host.trim_matches(['[', ']']).parse::<std::net::IpAddr>();
    host == "localhost" || address.is_ok_and(|address| address.is_loopback())
}

fn client(name: &'static str, bucket: &str, keys: Keys) -> Result<AmazonS3, SettingsError> {
    // Never those of the machine, which all three places would share.
    let (Some(id), Some(secret), Some(region)) = (keys.id, keys.secret, keys.region) else {
        return Err(SettingsError::Keys(name));
    };
    let options = ClientOptions::new().with_connect_timeout(CONNECT).with_timeout(REQUEST);
    let retry = RetryConfig {
        backoff: BackoffConfig::default(),
        max_retries: RETRIES,
        retry_timeout: REQUEST,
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
        if !is_private(&endpoint) {
            return Err(SettingsError::Plain(name));
        }
        plain = endpoint.starts_with("http://");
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
            return Ok(Self { name, location: Location::Folder(path) });
        }
        let Some(path) = url.strip_prefix("s3://") else { return Err(wrong) };
        let (bucket, prefix) = path.split_once('/').unwrap_or((path, ""));
        let known = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.');
        if bucket.is_empty() || !bucket.bytes().all(known) {
            return Err(wrong);
        }
        let prefix = Path::parse(prefix.trim_end_matches('/')).map_err(|_| wrong)?;
        let service = keys.endpoint.clone().unwrap_or_default();
        let service = service.trim_end_matches('/').to_ascii_lowercase();
        let client = Arc::new(client(name, bucket, keys)?);
        let bucket = bucket.to_owned();
        Ok(Self { name, location: Location::Bucket { service, bucket, prefix, client } })
    }

    pub const fn name(&self) -> &'static str {
        self.name
    }

    pub fn folder(&self) -> Option<&FilePath> {
        match &self.location {
            Location::Folder(folder) => Some(folder),
            Location::Bucket { .. } => None,
        }
    }

    pub fn overlaps(&self, other: &Self) -> bool {
        match (&self.location, &other.location) {
            (Location::Folder(a), Location::Folder(b)) => nested(&real(a), &real(b)),
            (
                Location::Bucket { service: at, bucket: a, prefix: from, .. },
                Location::Bucket { service: other_at, bucket: b, prefix: other_from, .. },
            ) => {
                let inside = |a: &Path, b: &Path| a.prefix_match(b).is_some();
                at == other_at && a == b && (inside(from, other_from) || inside(other_from, from))
            }
            _ => false,
        }
    }

    const fn failed(&self, source: Error) -> BackupError {
        BackupError::Place { place: self.name, source }
    }

    pub fn unexpected(&self, what: impl Into<String>) -> BackupError {
        BackupError::Unexpected { place: self.name, what: what.into() }
    }

    /// The store, and where in it everything is. A folder must exist: if it is where a disk
    /// belongs that is not mounted, creating it would write to the wrong disk.
    fn open(&self) -> Result<(Arc<dyn ObjectStore>, Path), BackupError> {
        match &self.location {
            Location::Folder(folder) => {
                let opened = LocalFileSystem::new_with_prefix(folder);
                let opened = opened.map_err(|error| self.failed(error))?.with_fsync(true);
                Ok((Arc::new(opened), Path::default()))
            }
            Location::Bucket { prefix, client, .. } => {
                Ok((Arc::<AmazonS3>::clone(client), prefix.clone()))
            }
        }
    }

    fn at(prefix: &Path, key: &str) -> Path {
        prefix.parts().chain(Path::from(key).parts()).collect()
    }

    /// Stores something new. If the key is taken already, returns what is there.
    pub async fn create(&self, key: &str, bytes: Bytes) -> Result<Option<Bytes>, BackupError> {
        let (store, prefix) = self.open()?;
        let path = Self::at(&prefix, key);
        match store.put_opts(&path, bytes.into(), PutMode::Create.into()).await {
            Ok(_) => Ok(None),
            Err(Error::AlreadyExists { .. }) => {
                let there = self.read(key).await?;
                there.map(Some).ok_or_else(|| self.unexpected(format!("{key} is gone again")))
            }
            Err(error) => Err(self.failed(error)),
        }
    }

    pub async fn read(&self, key: &str) -> Result<Option<Bytes>, BackupError> {
        let (store, prefix) = self.open()?;
        let read = async { store.get(&Self::at(&prefix, key)).await?.bytes().await };
        match read.await {
            Ok(bytes) => Ok(Some(bytes)),
            Err(Error::NotFound { .. }) => Ok(None),
            Err(error) => Err(self.failed(error)),
        }
    }

    /// Every key under this one, or all, in order.
    pub async fn list(&self, under: &str) -> Result<Vec<String>, BackupError> {
        let (store, prefix) = self.open()?;
        let under = Self::at(&prefix, under);
        let found = store.list(Some(&under)).map_ok(|object| {
            let parts = object.location.parts().skip(prefix.parts().count());
            parts.collect::<Path>().to_string()
        });
        let mut keys: Vec<_> = found.try_collect().await.map_err(|error| self.failed(error))?;
        keys.sort_unstable();
        Ok(keys)
    }

    pub async fn delete(&self, key: &str) -> Result<(), BackupError> {
        let (store, prefix) = self.open()?;
        match store.delete(&Self::at(&prefix, key)).await {
            Err(Error::NotFound { .. }) | Ok(()) => Ok(()),
            Err(error) => Err(self.failed(error)),
        }
    }

    /// The names of what is directly under this key.
    pub async fn names(&self, under: &str) -> Result<BTreeSet<String>, BackupError> {
        let mut names = BTreeSet::new();
        if let Location::Folder(folder) = &self.location {
            let mut entries = match tokio::fs::read_dir(folder.join(under)).await {
                Err(error) if error.kind() == ErrorKind::NotFound => return Ok(names),
                entries => entries?,
            };
            while let Some(entry) = entries.next_entry().await? {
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
        if let Location::Folder(folder) = &self.location {
            // The list leaves out files that were not completed, and they can have anything.
            return match tokio::fs::remove_dir_all(folder.join(under)).await {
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
        let (store, prefix) = self.open()?;
        let mut file = File::open(from).await?;
        let mut sum = Summing::new();
        let upload = store.put_multipart(&Self::at(&prefix, key)).await;
        let upload = upload.map_err(|error| self.failed(error))?;
        let mut upload = WriteMultipart::new_with_chunk_size(upload, PART);
        let mut buffer = vec![0; READ];
        loop {
            let read = file.read(&mut buffer).await?;
            let Some(bytes) = buffer.get(..read).filter(|bytes| !bytes.is_empty()) else { break };
            sum.add(bytes);
            let room = upload.wait_for_capacity(PARTS).await;
            room.map_err(|error| self.failed(error))?;
            upload.write(bytes);
        }
        upload.finish().await.map_err(|error| self.failed(error))?;
        Ok(sum.sum())
    }

    /// Reads a file from there, and writes it to `to` if that is given, which is synced.
    pub async fn download(&self, key: &str, to: Option<&FilePath>) -> Result<Sum, BackupError> {
        let (store, prefix) = self.open()?;
        let got = store.get(&Self::at(&prefix, key)).await;
        let mut parts = got.map_err(|error| self.failed(error))?.into_stream();
        let mut file = match to {
            Some(to) => Some(File::create_new(to).await?),
            None => None,
        };
        let mut sum = Summing::new();
        while let Some(bytes) = parts.try_next().await.map_err(|error| self.failed(error))? {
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

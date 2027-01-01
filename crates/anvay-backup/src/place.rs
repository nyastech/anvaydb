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
    BackoffConfig, ClientOptions, Error, ObjectStore, ObjectStoreExt, PutMode, RetryConfig,
};
use sha2::{Digest, Sha256};
use tokio::fs::File;
use tokio::io::AsyncWriteExt;
use tokio::sync::Semaphore;
use tokio::task::spawn_blocking;
use tokio::time::timeout;
use url::{Host, Url};

use crate::BackupError;
use crate::keys_file::KeysFile;
use crate::settings::{Keys, SettingsError, nested, real};

const CONNECT: Duration = Duration::from_secs(5);
/// How long nothing may arrive. A large file as a whole can take longer.
const SILENCE: Duration = Duration::from_secs(60);
const RETRYING: Duration = Duration::from_secs(180);
/// How long a folder may take to answer, as on a disk of another machine.
pub const OPEN: Duration = Duration::from_secs(10);
/// How long one step may take after that, such as a part of a file or completing it. While
/// one hangs, the staged files of a checkpoint keep every erasure from being complete.
const STEP: Duration = Duration::from_secs(600);
/// Calls that may wait for that at once.
const OPENING: usize = 4;
const RETRIES: usize = 2;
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
    keys: Used,
}

/// The keys of a place, for what no message may have in it.
enum Used {
    Fixed(Vec<String>),
    File(Arc<KeysFile>),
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

/// Never takes the keys of the machine, which all three places would share.
fn with_keys(name: &'static str, keys: &Keys) -> Result<(AmazonS3Builder, Used), SettingsError> {
    let builder = AmazonS3Builder::new();
    let given: Vec<_> = [&keys.id, &keys.secret, &keys.token].into_iter().flatten().collect();
    match (&keys.file, &keys.id, &keys.secret) {
        (Some(_), ..) if !given.is_empty() => Err(SettingsError::KeysTwice(name)),
        (Some(file), ..) => {
            let file = Arc::new(KeysFile::new(name, file.clone()));
            Ok((builder.with_credentials(Arc::<KeysFile>::clone(&file)), Used::File(file)))
        }
        (None, Some(id), Some(secret)) => {
            let mut builder = builder.with_access_key_id(id).with_secret_access_key(secret);
            if let Some(token) = &keys.token {
                builder = builder.with_token(token);
            }
            Ok((builder, Used::Fixed(given.into_iter().cloned().collect())))
        }
        _ => Err(SettingsError::Keys(name)),
    }
}

fn client(name: &'static str, bucket: &str, keys: Keys) -> Result<(AmazonS3, Used), SettingsError> {
    let (builder, used) = with_keys(name, &keys)?;
    let region = keys.region.ok_or(SettingsError::Keys(name))?;
    let options = ClientOptions::new()
        .with_connect_timeout(CONNECT)
        .with_timeout_disabled()
        .with_read_timeout(SILENCE);
    let retry = RetryConfig {
        backoff: BackoffConfig::default(),
        max_retries: RETRIES,
        retry_timeout: RETRYING,
    };
    let mut builder = builder
        .with_bucket_name(bucket)
        .with_region(region)
        .with_retry(retry)
        .with_disable_bulk_delete(true);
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
    Ok((builder.build().map_err(|_| SettingsError::Client(name))?, used))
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
            return Ok(Self { name, location, keys: Used::Fixed(Vec::new()) });
        }
        let Some(path) = url.strip_prefix("s3://") else { return Err(wrong) };
        let (bucket, prefix) = path.split_once('/').unwrap_or((path, ""));
        let known = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.');
        if bucket.is_empty() || !bucket.bytes().all(known) {
            return Err(wrong);
        }
        let prefix = Path::parse(prefix.trim_end_matches('/')).map_err(|_| wrong)?;
        let (client, keys) = client(name, bucket, keys)?;
        let (bucket, client) = (bucket.to_owned(), Arc::new(client));
        Ok(Self { name, location: Location::Bucket { bucket, prefix, client }, keys })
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

    pub const fn is_folder(&self) -> bool {
        matches!(self.location, Location::Folder { .. })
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
    pub fn failed(&self, error: &Error) -> BackupError {
        let secrets = match &self.keys {
            Used::Fixed(secrets) => secrets.clone(),
            Used::File(file) => file.secrets(),
        };
        let secrets = secrets.iter().filter(|secret| !secret.is_empty());
        let why = secrets.fold(error.to_string(), |why, secret| why.replace(secret, "[hidden]"));
        BackupError::Place { place: self.name, why }
    }

    pub fn unexpected(&self, what: impl Into<String>) -> BackupError {
        BackupError::Unexpected { place: self.name, what: what.into() }
    }

    /// The store, and where in it everything is. A folder must exist: if it is where a disk
    /// belongs that is not mounted, creating it would write to the wrong disk. What is put
    /// in it under `new` is only for this user.
    pub async fn open(
        &self, new: Option<&str>,
    ) -> Result<(Arc<dyn ObjectStore>, Path), BackupError> {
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

    pub fn at(prefix: &Path, key: &str) -> Path {
        prefix.parts().chain(Path::from(key).parts()).collect()
    }

    pub async fn within<T>(&self, step: impl Future<Output = T>) -> Result<T, BackupError> {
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
                self.settle(key).await?;
                let there = self.read(key).await?;
                there.map(Some).ok_or_else(|| self.unexpected(format!("{key} is gone again")))
            }
            Err(error) => Err(self.failed(&error)),
        }
    }

    /// Has the folders with this key written to the disk. An earlier try can have made the file
    /// and then failed at that, so that a power loss would take it away again.
    pub async fn settle(&self, key: &str) -> Result<(), BackupError> {
        let Some(folder) = self.folder().map(FilePath::to_owned) else { return Ok(()) };
        let file = folder.join(key);
        let sync = move || {
            let within = file.ancestors().skip(1).take_while(|path| path.starts_with(&folder));
            within.into_iter().try_for_each(|path| std::fs::File::open(path)?.sync_all())
        };
        let synced = self.within(spawn_blocking(sync)).await?;
        let synced = synced.map_err(|_| self.unexpected("a folder was not synced"))?;
        synced.map_err(|error| {
            self.failed(&Error::Generic { store: "folder", source: Box::new(error) })
        })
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
        if !self.is_folder() {
            return Ok(self.sizes(under, key).await?.into_keys().collect());
        }
        // A list of a folder goes through all files under it, also those before the key. So
        // only those folders are listed that can have later ones.
        let first = key.strip_prefix(under).and_then(|rest| rest.split('/').nth(1));
        let mut found = Vec::new();
        for name in self.names(under).await? {
            if first.is_none_or(|first| name.as_str() >= first) {
                found.extend(self.sizes(&format!("{under}/{name}"), key).await?.into_keys());
            }
        }
        Ok(found)
    }

    /// The same, with how many bytes each has.
    pub async fn sizes(
        &self, under: &str, key: &str,
    ) -> Result<BTreeMap<String, u64>, BackupError> {
        let (store, prefix) = self.open(None).await?;
        let (under, after) = (Self::at(&prefix, under), Self::at(&prefix, key));
        let mut found = store.list_with_offset(Some(&under), &after);
        let mut sizes = BTreeMap::new();
        // Each page has the whole time, since a list can have any number of them.
        while let Some(object) =
            self.within(found.try_next()).await?.map_err(|error| self.failed(&error))?
        {
            let parts = object.location.parts().skip(prefix.parts().count());
            sizes.insert(parts.collect::<Path>().to_string(), object.size);
        }
        Ok(sizes)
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

use std::collections::HashSet;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::sleep;
use std::time::{Duration, Instant};

use rocksdb::{
    BlockBasedOptions, ColumnFamily, ColumnFamilyDescriptor, DB, DBCompressionType, DBRecoveryMode,
    Direction, IteratorMode, Snapshot, WriteBatch, WriteOptions,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use uuid::Uuid;

use crate::checkpoint::clear_staging;
use crate::format::{DataDir, Format, create_private};
use crate::keys::{
    BELIEFS, CHANGES, CONTROL, CONTROL_SEQUENCE, DEPENDENTS_LISTED, ERASURES, EVENTS, FAMILIES,
    JOBS, KNOWLEDGE, Key, Kind, META, STORE_ID, VECTORS, VOTES_LISTED,
};
use crate::queue::QueueIndex;
use crate::records::{decode, encode};
use crate::share::Passenger;
use crate::vectors::copies::{Cache, Copies};
use crate::wal::LiveLog;
use crate::{StoreError, wal};

/// How long work in the background lets others go first, at most.
const BACKGROUND_PATIENCE: Duration = Duration::from_millis(100);

/// Where a test can interrupt a commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultPoint {
    /// Before a family of records is made that an earlier version did not have.
    BeforeFamily,
    BeforeCommit,
    AfterCommit,
}

/// A raw key and its decoded record.
pub type Row<T> = (Box<[u8]>, T);
type FaultHook = Box<dyn Fn(FaultPoint) -> Result<(), StoreError> + Send + Sync>;

#[derive(Default)]
pub struct Options {
    /// Called around every commit. Only tests set this.
    pub fault: Option<FaultHook>,
    /// Prepares the store for vectors. Servers without them cannot open it then.
    pub vectors: bool,
    /// Makes searches among many vectors faster. Nothing they find depends on it.
    pub copies: Option<Copies>,
    /// Opens only a store that is being restored. Without it, such a store is refused.
    pub isolated: bool,
}

impl Options {
    fn reach(&self, point: FaultPoint) -> Result<(), StoreError> {
        reach(self.fault.as_ref(), point)
    }
}

fn reach(fault: Option<&FaultHook>, point: FaultPoint) -> Result<(), StoreError> {
    fault.map_or(Ok(()), |hook| hook(point))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordCounts {
    pub events: usize,
    pub receipts: usize,
    pub jobs: usize,
    pub changes: usize,
}

/// The files outside `RocksDB` that must agree with it.
pub struct Files {
    pub(crate) directory: DataDir,
    log: LiveLog,
}

impl Files {
    fn record_write(&mut self) -> Result<(), StoreError> {
        self.directory.record_write(&mut self.log)
    }

    fn confirm(&mut self) -> Result<(), StoreError> {
        self.log.confirm(&self.directory.database())
    }
}

pub struct Store {
    // Dropped in this order: the database closes before the lock is released.
    pub(crate) db: DB,
    pub(crate) files: Mutex<Files>,
    /// Held while this process may make `RocksDB` start new logs.
    pub(crate) moving: Mutex<()>,
    /// Whether there is a checkpoint, which uses the only folder for one.
    pub(crate) staged: Arc<AtomicBool>,
    data_dir: PathBuf,
    id: Uuid,
    coordinator: Mutex<()>,
    /// How many writers want the coordinator lock.
    waiting: AtomicUsize,
    pub(crate) queue: Mutex<QueueIndex>,
    pub(crate) copies: Cache,
    pub(crate) passenger: Mutex<Option<Passenger>>,
    /// Tenants whose newest change by scope is unknown because of damage.
    pub(crate) unmarked: Mutex<HashSet<Uuid>>,
    /// What rests on each event is unknown because of damage.
    pub(crate) unlisted: AtomicBool,
    writable: AtomicBool,
    pub(crate) expects_stored: AtomicBool,
    fault: Option<FaultHook>,
}

/// Synced, with the WAL on. Every write uses these options.
fn durable() -> WriteOptions {
    let mut options = WriteOptions::default();
    options.set_sync(true);
    options.disable_wal(false);
    options
}

fn family<'a>(db: &'a DB, name: &str) -> Result<&'a ColumnFamily, StoreError> {
    db.cf_handle(name).ok_or(StoreError::Inconsistent("column family is missing"))
}

fn record_options() -> rocksdb::Options {
    let mut options = rocksdb::Options::default();
    options.set_compression_type(DBCompressionType::Lz4);
    options
}

/// Large values that are read in order, and do not compress.
fn vector_options() -> rocksdb::Options {
    let mut blocks = BlockBasedOptions::default();
    blocks.set_block_size(64 * 1024);
    let mut options = rocksdb::Options::default();
    options.set_block_based_table_factory(&blocks);
    options.set_compression_type(DBCompressionType::None);
    options
}

fn open_directory(data_dir: &Path, isolated: bool) -> Result<DataDir, StoreError> {
    let mut directory = DataDir::open(data_dir, isolated)?;
    clear_staging(data_dir)?;
    repair_log(&mut directory)?;
    Ok(directory)
}

/// Finishes what a power loss interrupted, or refuses a damaged log.
fn repair_log(directory: &mut DataDir) -> Result<(), StoreError> {
    let repair = wal::check(&directory.database(), &directory.format())?;
    let Some(repair) = repair else { return Ok(()) };
    if repair.empties_log() {
        directory.record_emptied(repair.number)?;
    }
    repair.apply()
}

fn open_database(path: &Path, format: Format, wanted: &Options) -> Result<DB, StoreError> {
    if !format.initialized {
        // An existing data directory keeps its permissions, but what is stored
        // in it is private.
        create_private(path)?;
    }
    // The manifest has the first and last key of every file, also of those that are gone,
    // and keys can have names in them. So each change of files starts a new one. That is
    // cheap: it is small, and files change only with every flush or compaction.
    let mut options = rocksdb::Options::default()
        .get_options_from_string("max_manifest_file_size=0;max_manifest_space_amp_pct=0")?;
    // Large files reach the disk in small portions, or one long sync would hold up the
    // short ones that captures wait for.
    options.set_bytes_per_sync(1024 * 1024);
    // Once initialized, missing files mean lost data, never a new store.
    options.create_if_missing(!format.initialized);
    options.create_missing_column_families(!format.initialized);
    // A torn final record was never acknowledged, so it may be dropped. Any
    // other damage must stop startup, not discard the writes after it.
    options.set_wal_recovery_mode(DBRecoveryMode::TolerateCorruptedTailRecords);
    options.set_track_and_verify_wals_in_manifest(true);
    // Families do not inherit these options, so each gets its own.
    let mut families: Vec<_> =
        FAMILIES.map(|name| ColumnFamilyDescriptor::new(name, record_options())).into();
    // Every family that exists must be opened.
    let created = path.join("CURRENT").exists();
    let existing = if created { DB::list_cf(&options, path)? } else { Vec::new() };
    let has = |family: &str| existing.iter().any(|name| name == family);
    let has_vectors = has(VECTORS);
    // Families that later versions added.
    let (known, added): (Vec<_>, Vec<_>) =
        [KNOWLEDGE, ERASURES, BELIEFS, CONTROL].into_iter().partition(|f| has(f));
    families.extend(known.iter().map(|name| ColumnFamilyDescriptor::new(*name, record_options())));
    if has_vectors {
        families.push(ColumnFamilyDescriptor::new(VECTORS, vector_options()));
    }
    let mut db = DB::open_cf_descriptors(&options, path, families)?;
    for name in added {
        wanted.reach(FaultPoint::BeforeFamily)?;
        db.create_cf(name, &record_options())?;
    }
    if wanted.vectors && !has_vectors {
        db.create_cf(VECTORS, &vector_options())?;
    }
    // Opening replaces a torn log. Its removal must be durable before new writes,
    // or a later start would see records after a torn one and refuse to run.
    File::open(path)?.sync_all()?;
    Ok(db)
}

/// Checks that the database is the one of the directory. A new one becomes that.
fn identify(db: &DB, directory: &mut DataDir, log: &mut LiveLog) -> Result<(), StoreError> {
    let format = directory.format();
    let identity = db.get_cf(family(db, META)?, STORE_ID)?;
    match identity.map(|bytes| decode::<Uuid>(&bytes)).transpose()? {
        Some(id) if id == format.store_id => Ok(()),
        Some(_) => Err(StoreError::Inconsistent("FORMAT and database identities differ")),
        None if format.initialized => Err(StoreError::Inconsistent("database has no identity")),
        None => {
            db.write_opt(first_records(db, format.store_id)?, &durable())?;
            directory.record_write(log)
        }
    }
}

/// What a new store starts with.
fn first_records(db: &DB, store_id: Uuid) -> Result<WriteBatch, StoreError> {
    let mut batch = WriteBatch::default();
    batch.put_cf(family(db, META)?, STORE_ID, encode(&store_id)?);
    // There is nothing to list yet.
    batch.put_cf(family(db, META)?, DEPENDENTS_LISTED, encode(&true)?);
    batch.put_cf(family(db, META)?, VOTES_LISTED, encode(&true)?);
    Ok(batch)
}

impl Store {
    /// Opens or creates the store in `data_dir`.
    ///
    /// # Errors
    /// Fails if the format is unsupported, another process owns the directory,
    /// or the files are inconsistent.
    pub fn open(data_dir: &Path, options: Options) -> Result<Self, StoreError> {
        let mut directory = open_directory(data_dir, options.isolated)?;
        let format = directory.format();
        let db = open_database(&directory.database(), format, &options)?;
        let mut log = LiveLog::find(&directory.database())?;
        identify(&db, &mut directory, &mut log)?;
        directory.mark_initialized()?;
        let store = Self {
            db,
            files: Mutex::new(Files { directory, log }),
            moving: Mutex::new(()),
            staged: Arc::default(),
            data_dir: data_dir.to_owned(),
            id: format.store_id,
            coordinator: Mutex::new(()),
            waiting: AtomicUsize::default(),
            queue: Mutex::default(),
            copies: Cache::new(options.copies),
            passenger: Mutex::default(),
            unmarked: Mutex::default(),
            unlisted: AtomicBool::new(false),
            writable: AtomicBool::new(true),
            expects_stored: AtomicBool::new(false),
            fault: options.fault,
        };
        store.start_ledger()?;
        // Whatever the settings are now, there can be a checkpoint that would bring back what
        // is erased from here on.
        if store.stored_control()?.is_some() {
            store.expect_stored();
        }
        store.load_queue()?;
        store.mark_old_scopes()?;
        store.list_dependents()?;
        store.list_votes()?;
        Ok(store)
    }

    #[must_use]
    pub const fn store_id(&self) -> Uuid {
        self.id
    }

    /// Where the store was opened. Everything derived from it belongs there too.
    #[must_use]
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// False once a storage failure has stopped writes.
    #[must_use]
    pub fn is_writable(&self) -> bool {
        self.writable.load(Ordering::Acquire)
    }

    /// Proves the durable write path works by syncing a small record.
    ///
    /// # Errors
    /// Returns the storage failure, after which writes stay disabled.
    pub fn check_ready(&self) -> Result<(), StoreError> {
        let _guard = self.begin()?;
        let mut batch = WriteBatch::default();
        self.put(&mut batch, META, b"readiness_probe", &true)?;
        self.commit(batch)
    }

    /// Takes the coordinator lock. Hold it from the first conditional read
    /// until the commit returns.
    pub(crate) fn begin(&self) -> Result<MutexGuard<'_, ()>, StoreError> {
        self.waiting.fetch_add(1, Ordering::Relaxed);
        // The lock guards no data, so a panicked holder leaves nothing torn.
        let guard = self.coordinator.lock().unwrap_or_else(PoisonError::into_inner);
        self.waiting.fetch_sub(1, Ordering::Relaxed);
        if self.writable.load(Ordering::Acquire) {
            self.copies.begin();
            Ok(guard)
        } else {
            Err(StoreError::WritesDisabled)
        }
    }

    /// Like [`Self::begin`], for work in the background with many writes in a row. The lock
    /// is not fair: without this, whoever just released it gets it again before a request
    /// that waits for it has woken up.
    pub(crate) fn begin_last(&self) -> Result<MutexGuard<'_, ()>, StoreError> {
        let end = Instant::now() + BACKGROUND_PATIENCE;
        while self.waiting.load(Ordering::Relaxed) > 0 && Instant::now() < end {
            sleep(Duration::from_micros(100));
        }
        self.begin()
    }

    /// Writes one synced batch. After a failure the durable outcome is unknown,
    /// so all writes stop until a restart replays the WAL.
    pub(crate) fn commit(&self, batch: WriteBatch) -> Result<(), StoreError> {
        self.copies.apply();
        let result = self
            .reach(FaultPoint::BeforeCommit)
            // Writing to a log that was cut short would hide the loss by growing it.
            .and_then(|()| self.confirm_log())
            .and_then(|()| self.db.write_opt(batch, &durable()).map_err(StoreError::from))
            .and_then(|()| self.record_write())
            .and_then(|()| self.reach(FaultPoint::AfterCommit));
        // After a failure, the copies must not be trusted again before they are cleared.
        if result.is_ok() {
            self.copies.written();
        }
        self.stop_writes_on_failure(result)
    }

    /// Confirms that earlier writes are still durable, before reporting success
    /// for a request that needs no new write.
    pub(crate) fn confirm_durable(&self) -> Result<(), StoreError> {
        self.stop_writes_on_failure(self.confirm_log())
    }

    fn confirm_log(&self) -> Result<(), StoreError> {
        self.files.lock().unwrap_or_else(PoisonError::into_inner).confirm()
    }

    fn stop_writes_on_failure(&self, result: Result<(), StoreError>) -> Result<(), StoreError> {
        if result.is_err() {
            self.writable.store(false, Ordering::Release);
            self.copies.clear();
        }
        result
    }

    fn record_write(&self) -> Result<(), StoreError> {
        // Only changed after the disk is, so a panicked holder leaves nothing torn.
        self.files.lock().unwrap_or_else(PoisonError::into_inner).record_write()
    }

    /// The number of the log that receives writes.
    pub(crate) fn live_log(&self) -> u64 {
        self.files.lock().unwrap_or_else(PoisonError::into_inner).log.number()
    }

    /// Notes whether this process may make `RocksDB` start new logs.
    pub(crate) fn let_log_move(&self, may_move: bool) {
        self.files.lock().unwrap_or_else(PoisonError::into_inner).log.may_move = may_move;
    }

    fn reach(&self, point: FaultPoint) -> Result<(), StoreError> {
        reach(self.fault.as_ref(), point)
    }

    pub(crate) fn family(&self, name: &str) -> Result<&ColumnFamily, StoreError> {
        family(&self.db, name)
    }

    pub(crate) fn get<T: DeserializeOwned>(
        &self, family: &str, key: &[u8],
    ) -> Result<Option<T>, StoreError> {
        self.db.get_pinned_cf(self.family(family)?, key)?.map(|bytes| decode(&bytes)).transpose()
    }

    /// A consistent view, for decisions that depend on more than one record.
    pub(crate) fn snapshot(&self) -> Snapshot<'_> {
        self.db.snapshot()
    }

    pub(crate) fn get_at<T: DeserializeOwned>(
        &self, snapshot: &Snapshot<'_>, family: &str, key: &[u8],
    ) -> Result<Option<T>, StoreError> {
        let value = snapshot.get_pinned_cf(self.family(family)?, key)?;
        value.map(|bytes| decode(&bytes)).transpose()
    }

    pub(crate) fn put<T: Serialize>(
        &self, batch: &mut WriteBatch, family: &str, key: &[u8], record: &T,
    ) -> Result<(), StoreError> {
        batch.put_cf(self.family(family)?, key, encode(record)?);
        Ok(())
    }

    pub(crate) fn delete(
        &self, batch: &mut WriteBatch, family: &str, key: &[u8],
    ) -> Result<(), StoreError> {
        batch.delete_cf(self.family(family)?, key);
        Ok(())
    }

    /// Raises a stored counter as part of the batch and returns its new value.
    /// Call it once per batch, holding the coordinator lock.
    pub(crate) fn advance(
        &self, batch: &mut WriteBatch, key: &[u8], by: u64,
    ) -> Result<u64, StoreError> {
        let next = self.get::<u64>(META, key)?.unwrap_or(0) + by;
        self.put(batch, META, key, &next)?;
        Ok(next)
    }

    /// The number of durable identity and permission changes so far.
    ///
    /// # Errors
    /// Fails if the counter cannot be read.
    pub fn control_sequence(&self) -> Result<u64, StoreError> {
        Ok(self.get(META, CONTROL_SEQUENCE)?.unwrap_or(0))
    }

    /// Counts one tenant's capture records. For maintenance and tests; no HTTP
    /// route exposes it.
    ///
    /// # Errors
    /// Fails if a scan fails.
    pub fn record_counts(&self, tenant: Uuid) -> Result<RecordCounts, StoreError> {
        // One view, so a capture committed meanwhile is counted fully or not at all.
        let view = self.snapshot();
        Ok(RecordCounts {
            events: self.count(&view, EVENTS, Kind::Event, tenant)?,
            receipts: self.count(&view, EVENTS, Kind::Receipt, tenant)?,
            jobs: self.count(&view, JOBS, Kind::Job, tenant)?,
            changes: self.count(&view, CHANGES, Kind::Change, tenant)?,
        })
    }

    /// Decodes every record under a key prefix.
    pub(crate) fn scan<T: DeserializeOwned>(
        &self, family: &str, prefix: &[u8],
    ) -> Result<Vec<Row<T>>, StoreError> {
        self.scan_at(&self.snapshot(), family, prefix)
    }

    pub(crate) fn scan_at<T: DeserializeOwned>(
        &self, view: &Snapshot<'_>, family: &str, prefix: &[u8],
    ) -> Result<Vec<Row<T>>, StoreError> {
        let start = IteratorMode::From(prefix, Direction::Forward);
        let mut found = Vec::new();
        for entry in view.iterator_cf(self.family(family)?, start) {
            let (key, value) = entry?;
            if !key.starts_with(prefix) {
                break;
            }
            found.push((key, decode(&value)?));
        }
        Ok(found)
    }

    fn count(
        &self, view: &Snapshot<'_>, family: &str, kind: Kind, tenant: Uuid,
    ) -> Result<usize, StoreError> {
        let prefix = Key::tenant(kind, tenant).into_bytes();
        let start = IteratorMode::From(&prefix, Direction::Forward);
        let mut count = 0;
        for entry in view.iterator_cf(self.family(family)?, start) {
            if !entry?.0.starts_with(&prefix) {
                break;
            }
            count += 1;
        }
        Ok(count)
    }
}

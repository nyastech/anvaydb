//! Checks the write-ahead log before `RocksDB` replays it.
//!
//! `RocksDB` treats a record whose length runs past the end of the file as a
//! torn final write and drops it with everything after it. Damage to a length
//! field looks the same, so acknowledged events could disappear silently. Each
//! write is synced before the next begins, so nothing valid can follow a write
//! that was really torn, except pieces of that same write. If something else does,
//! the log is damaged.

use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::StoreError;

const BLOCK: usize = 32 * 1024;
const HEADER: usize = 7;
/// What disks and file systems write at once, or a part of it.
const PAGE: usize = 4 * 1024;
const MISSING: StoreError = StoreError::Inconsistent("the write-ahead log is missing");
const DAMAGED: StoreError = StoreError::Inconsistent("the write-ahead log is damaged");
const FIRST: u8 = 2;
const MIDDLE: u8 = 3;
const LAST: u8 = 4;
const CRC_MASK_DELTA: u32 = 0xA282_EAD8;

/// The type and end of the valid record at `at` in a block, if there is one. The layout is a masked
/// CRC-32C (4 bytes), the payload length (2), the type (1) and the payload. The
/// CRC covers the type and payload. Records never cross a block boundary.
fn record(block: &[u8], at: usize) -> Option<(u8, usize)> {
    let &[c0, c1, c2, c3, low, high, kind] = block.get(at..at + HEADER)?.first_chunk::<HEADER>()?;
    let end = at + HEADER + usize::from(u16::from_le_bytes([low, high]));
    // The types this configuration writes. All are control characters, which
    // JSON escapes, so stored text cannot imitate a record.
    if !matches!(kind, 1..=4 | 9 | 10) {
        return None;
    }
    let crc = crc32c::crc32c(block.get(at + HEADER - 1..end)?);
    let masked = crc.rotate_right(15).wrapping_add(CRC_MASK_DELTA);
    (masked == u32::from_le_bytes([c0, c1, c2, c3])).then_some((kind, end))
}

/// Whether some page of the piece at `at` was never written. Files grow with
/// zeros, and hardly any record holds so many in a row.
fn has_lost_page(block: &[u8], at: usize) -> bool {
    (0..block.len()).step_by(PAGE).any(|page| {
        let part = block.get(page.max(at)..(page + PAGE).min(block.len()));
        part.is_some_and(|part| part.len() >= HEADER && part.iter().all(|byte| *byte == 0))
    })
}

/// What is known about one log.
struct Scan {
    /// It ends with a whole write.
    whole: bool,
    /// The number of valid records.
    records: usize,
    /// Where the final write starts, if one of its pages never arrived. `RocksDB`
    /// would call that damage.
    torn: Option<u64>,
}

/// The state while reading one log.
#[derive(Default)]
struct Reader {
    records: usize,
    /// In the middle of a write.
    unfinished: bool,
    /// Where the present write starts.
    start: u64,
    /// An invalid piece was found, and whether a lost page explains it.
    ended: Option<bool>,
    /// Pieces of the last write that follow the invalid one.
    later: Option<u8>,
}

impl Reader {
    /// Reads valid pieces from the start of a block. Returns where they end.
    fn valid(&mut self, block: &[u8], offset: u64) -> Result<usize, StoreError> {
        let mut at = 0;
        // A block's last few bytes are padding when no header fits in them.
        while at < block.len() && BLOCK - at >= HEADER {
            if !self.unfinished {
                self.start = offset + at as u64;
            }
            let Some((kind, end)) = record(block, at) else {
                self.ended = Some(has_lost_page(block, at));
                break;
            };
            // A large write is split into a first, any middle and a last piece.
            let continues = matches!(kind, MIDDLE | LAST);
            if continues != self.unfinished {
                return Err(DAMAGED);
            }
            self.unfinished = matches!(kind, FIRST | MIDDLE);
            (at, self.records) = (end, self.records + 1);
        }
        Ok(at)
    }

    /// Looks for valid pieces after an invalid one. The disk may write the pages
    /// of one write in any order, so a power loss can leave its later pieces
    /// without an earlier one. Each of those starts a block. Anything else means
    /// that a finished write was damaged.
    fn invalid(&mut self, block: &[u8], from: usize) -> Result<(), StoreError> {
        let mut at = from;
        while at < block.len() {
            let Some((kind, end)) = record(block, at) else {
                at += 1;
                continue;
            };
            let same_write = at == 0 && matches!(kind, MIDDLE | LAST) && self.later != Some(LAST);
            if self.ended != Some(true) || !same_write {
                return Err(DAMAGED);
            }
            self.later = Some(kind);
            at = end;
        }
        Ok(())
    }
}

/// Reads one log a block at a time, so its size does not matter. Fails if it was
/// damaged before its final write.
fn scan(mut log: impl Read) -> Result<Scan, StoreError> {
    let (mut reader, mut offset) = (Reader::default(), 0);
    let mut block = Vec::with_capacity(BLOCK);
    loop {
        block.clear();
        log.by_ref().take(BLOCK as u64).read_to_end(&mut block)?;
        if block.is_empty() {
            let Reader { records, unfinished, start, ended, .. } = reader;
            let whole = !unfinished && ended.is_none();
            return Ok(Scan { whole, records, torn: (ended == Some(true)).then_some(start) });
        }
        let at = if reader.ended.is_none() { reader.valid(&block, offset)? } else { 0 };
        if reader.ended.is_some() {
            reader.invalid(&block, at)?;
        }
        offset += block.len() as u64;
    }
}

/// Every log file with its number, oldest first. Numbers only ever increase.
fn logs(database: &Path) -> Result<Vec<(u64, PathBuf)>, StoreError> {
    let mut logs = Vec::new();
    for entry in fs::read_dir(database)? {
        let path = entry?.path();
        if path.extension().is_some_and(|extension| extension == "log") {
            let stem = path.file_stem().and_then(|stem| stem.to_str());
            let number = stem.and_then(|stem| stem.parse().ok());
            logs.push((number.ok_or(StoreError::Inconsistent("unknown log file name"))?, path));
        }
    }
    logs.sort_unstable();
    Ok(logs)
}

/// The log that receives writes.
pub struct LiveLog {
    pub number: u64,
    path: PathBuf,
    /// Device and inode. `RocksDB` keeps the file open, so they cannot be reused.
    identity: (u64, u64),
    length: u64,
}

impl LiveLog {
    /// Finds the newest log. Call it once the database is open.
    pub fn find(database: &Path) -> Result<Self, StoreError> {
        let (number, path) = logs(database)?.pop().ok_or(MISSING)?;
        let metadata = fs::metadata(&path)?;
        let identity = (metadata.dev(), metadata.ino());
        Ok(Self { number, path, identity, length: metadata.len() })
    }

    /// The log's length, if its path still names the file `RocksDB` writes to.
    fn current_length(&self) -> Option<u64> {
        let metadata = fs::metadata(&self.path).ok()?;
        ((metadata.dev(), metadata.ino()) == self.identity).then_some(metadata.len())
    }

    /// Confirms that earlier writes are still on disk, when nothing new is written.
    pub fn confirm(&self) -> Result<(), StoreError> {
        let intact = self.current_length().is_some_and(|length| length >= self.length);
        if intact { Ok(()) } else { Err(MISSING) }
    }

    /// Confirms that the latest write is in a log that still exists. Writes to
    /// a deleted or replaced file succeed, but would be gone after a restart. The folder is
    /// listed only when `RocksDB` has moved to a new log.
    pub fn follow(&mut self, database: &Path) -> Result<(), StoreError> {
        if let Some(length) = self.current_length()
            && length > self.length
        {
            self.length = length;
            return Ok(());
        }
        let newest = Self::find(database)?;
        // The write went to the new log, so an empty one is not where it went.
        if newest.number <= self.number || newest.length == 0 {
            return Err(MISSING);
        }
        *self = newest;
        Ok(())
    }
}

/// Refuses a database whose log was damaged anywhere before its final write,
/// which may be in an earlier file than the newest one. `acknowledged` is the
/// newest log known to hold an acknowledged write. Only a newer one replaces it.
/// A final write in pieces is cut off, since `RocksDB` would refuse it.
pub fn check(database: &Path, acknowledged: u64) -> Result<(), StoreError> {
    if !database.try_exists()? {
        return Ok(());
    }
    let logs = logs(database)?;
    if logs.last().map_or(0, |(number, _)| *number) < acknowledged {
        return Err(MISSING);
    }
    let (mut ended, mut last) = (false, None);
    for (_, path) in logs {
        let Scan { whole, records, torn } = scan(File::open(&path)?)?;
        if ended && records > 0 {
            return Err(DAMAGED);
        }
        ended |= !whole;
        last = last.or_else(|| torn.map(|start| (path, start)));
    }
    if let Some((path, start)) = last {
        tracing::warn!("dropped a final write that a power loss had cut into pieces");
        let log = File::options().write(true).open(path)?;
        log.set_len(start)?;
        log.sync_all()?;
    }
    Ok(())
}

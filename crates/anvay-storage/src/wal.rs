//! Checks the write-ahead log before `RocksDB` replays it.
//!
//! `RocksDB` treats a record whose length runs past the end of the file as a
//! torn final write and drops it with everything after it. Damage to a length
//! field looks the same, so acknowledged events could disappear silently. Each
//! write is synced before the next begins, so nothing valid can follow a write
//! that was really torn, except pieces of that same write. If something else does,
//! the log is damaged.

use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::StoreError;
use crate::format::Format;

const BLOCK: usize = 32 * 1024;
const HEADER: usize = 7;
/// What disks and file systems write at once, or a part of it.
const PAGE: usize = 4 * 1024;
const MISSING: StoreError = StoreError::Inconsistent("the write-ahead log is missing");
const DAMAGED: StoreError = StoreError::Inconsistent("the write-ahead log is damaged");
const FULL: u8 = 1;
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

/// What an invalid piece says about the write it belongs to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Broken {
    /// Nothing shows that this is the final write. `RocksDB` decides.
    Unclear,
    /// A whole page is empty. `RocksDB` would take that for the end of the log, but
    /// it is not if anything follows.
    End,
    /// It is part of a large final write, if later pieces of that follow.
    TornIfContinued,
    /// It is part of a large final write of which a page never arrived.
    Torn,
}

/// Judges the invalid piece at `at`. Files grow with zeros, so a page that never
/// arrived is empty. That alone proves nothing: a disk that loses pages may have
/// lost confirmed writes in them, and then startup must stop.
fn judge(block: &[u8], at: usize, unfinished: bool) -> Broken {
    let is_empty = |from, to| {
        let part = block.get(from..to).unwrap_or_default();
        !part.is_empty() && part.iter().all(|byte| *byte == 0)
    };
    let pages = (0..block.len()).step_by(PAGE);
    let lost = pages.map(|page| (page.max(at), (page + PAGE).min(block.len())));
    if !lost.filter(|(from, to)| from + HEADER <= *to).any(|(from, to)| is_empty(from, to)) {
        return Broken::Unclear;
    }
    let header = block.get(at..at + HEADER).and_then(<[u8]>::first_chunk::<HEADER>);
    match header {
        // The page still has its content from before this write, so it did arrive
        // earlier, and only what this write added is missing. An empty page at the
        // start of a block shows less: a write may have ended in it, and others
        // may have followed.
        Some([0, 0, 0, 0, 0, 0, 0]) if !unfinished && !at.is_multiple_of(PAGE) => {
            Broken::TornIfContinued
        }
        Some([0, 0, 0, 0, 0, 0, 0]) => Broken::End,
        // The header arrived, and nothing comes after what it announces.
        Some([_, _, _, _, low, high, kind]) => {
            let end = at + HEADER + usize::from(u16::from_le_bytes([*low, *high]));
            let torn = match *kind {
                FULL => !unfinished && end == block.len() && end < BLOCK,
                FIRST => !unfinished && end >= block.len(),
                MIDDLE | LAST => unfinished && end >= block.len(),
                _ => false,
            };
            if torn { Broken::Torn } else { Broken::Unclear }
        }
        None => Broken::Unclear,
    }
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
    /// The first invalid piece.
    ended: Option<Broken>,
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
                self.ended = Some(judge(block, at, self.unfinished));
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
        let rest = block.get(from..).unwrap_or_default();
        if self.ended == Some(Broken::End) && rest.iter().any(|byte| *byte != 0) {
            return Err(DAMAGED);
        }
        // Nothing at all may follow the last piece of the final write.
        if self.later == Some(LAST) {
            return Err(DAMAGED);
        }
        while at < block.len() {
            let Some((kind, end)) = record(block, at) else {
                at += 1;
                continue;
            };
            let same_write = at == 0 && matches!(kind, MIDDLE | LAST) && self.later != Some(LAST);
            if matches!(self.ended, Some(Broken::Unclear | Broken::End)) || !same_write {
                return Err(DAMAGED);
            }
            self.later = Some(kind);
            if kind == LAST && end < block.len() {
                return Err(DAMAGED);
            }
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
            let Reader { records, unfinished, start, ended, later } = reader;
            let whole = !unfinished && ended.is_none();
            let torn = match ended {
                Some(Broken::Torn) => true,
                Some(Broken::TornIfContinued) => later.is_some(),
                Some(Broken::Unclear | Broken::End) | None => false,
            };
            return Ok(Scan { whole, records, torn: torn.then_some(start) });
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
    number: u64,
    path: PathBuf,
    /// Tells whether the log has grown, also once its path is gone.
    file: File,
    length: u64,
    /// This process makes `RocksDB` start new logs at the moment, so that the present one
    /// may be gone before anything is written to a newer one. At any other time, a
    /// newer log comes with a write, and a missing one was lost.
    pub may_move: bool,
}

impl LiveLog {
    /// Finds the newest log. Call it once the database is open.
    pub fn find(database: &Path) -> Result<Self, StoreError> {
        let (number, path) = logs(database)?.pop().ok_or(MISSING)?;
        let file = File::open(&path)?;
        let length = file.metadata()?.len();
        Ok(Self { number, path, file, length, may_move: false })
    }

    pub const fn number(&self) -> u64 {
        self.number
    }

    /// Makes sure that what was written to this log is not lost. `RocksDB` moves to a
    /// newer log before it removes one that it no longer needs. Then this follows.
    fn check_path(&mut self, database: &Path) -> Result<(), StoreError> {
        match fs::metadata(&self.path) {
            Ok(there) => {
                let own = self.file.metadata()?;
                let same = (there.dev(), there.ino()) == (own.dev(), own.ino());
                if same && there.len() >= self.length { Ok(()) } else { Err(MISSING) }
            }
            Err(error) if self.may_move && error.kind() == ErrorKind::NotFound => {
                let newest = Self::find(database)?;
                if newest.number <= self.number {
                    return Err(MISSING);
                }
                *self = Self { may_move: true, ..newest };
                Ok(())
            }
            Err(_) => Err(MISSING),
        }
    }

    /// Confirms that earlier writes are still on disk, when nothing new is written.
    pub fn confirm(&mut self, database: &Path) -> Result<(), StoreError> {
        self.check_path(database)
    }

    /// Confirms that the latest write is in a log that still exists, or that `RocksDB`
    /// has removed since, and returns its number. Writes to a deleted or replaced file
    /// succeed, but would be gone after a restart. The folder is listed only when
    /// `RocksDB` has moved to a new log.
    pub fn follow(&mut self, database: &Path) -> Result<u64, StoreError> {
        let length = self.file.metadata()?.len();
        if length > self.length {
            let number = self.number;
            self.length = length;
            self.check_path(database)?;
            return Ok(number);
        }
        let newest = Self::find(database)?;
        // The write went to the new log, so an empty one is not where it went.
        if newest.number <= self.number || newest.length == 0 {
            return Err(MISSING);
        }
        *self = Self { may_move: self.may_move, ..newest };
        Ok(self.number)
    }
}

/// The number of the oldest log that is left.
pub fn oldest(database: &Path) -> Result<u64, StoreError> {
    logs(database)?.first().map(|(number, _)| *number).ok_or(MISSING)
}

/// Refuses a database whose log was damaged anywhere before its final write,
/// which may be in an earlier file than the newest one. Only a newer log replaces
/// the newest one known to hold an acknowledged write.
/// A final write in pieces has to be cut off, since `RocksDB` would refuse it.
pub fn check(database: &Path, format: &Format) -> Result<Option<Repair>, StoreError> {
    let acknowledged = format.newest_log;
    if !database.try_exists()? {
        return Ok(None);
    }
    let logs = logs(database)?;
    if logs.last().map_or(0, |(number, _)| *number) < acknowledged {
        return Err(MISSING);
    }
    let (mut ended, mut last) = (false, None);
    for (number, path) in logs {
        // `acknowledged` moves on before a write is confirmed, so all that a newer log
        // can hold is the unfinished first write since the last start.
        let unconfirmed = number > acknowledged && !ended;
        let Scan { whole, records, torn } = match scan(File::open(&path)?) {
            Ok(scan) if scan.whole || !unconfirmed => scan,
            Err(error) if !error.is_damage() || !unconfirmed => return Err(error),
            _ => Scan { whole: false, records: 0, torn: Some(0) },
        };
        // An earlier start may have emptied it, but only if the older logs were whole.
        let emptied = number == format.emptied_log && !ended;
        if number == acknowledged && records == 0 && !emptied {
            return Err(DAMAGED);
        }
        if ended && (records > 0 || torn.is_some()) {
            return Err(DAMAGED);
        }
        ended |= !whole;
        last = last.or_else(|| torn.map(|start| Repair { number, path, start }));
    }
    Ok(last)
}

/// A final write to cut off.
pub struct Repair {
    pub number: u64,
    path: PathBuf,
    start: u64,
}

impl Repair {
    /// Whether nothing else is in the log.
    pub const fn empties_log(&self) -> bool {
        self.start == 0
    }

    pub fn apply(self) -> Result<(), StoreError> {
        tracing::warn!("dropped a final write that a power loss had cut into pieces");
        let log = File::options().write(true).open(self.path)?;
        log.set_len(self.start)?;
        Ok(log.sync_all()?)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use uuid::Uuid;

    use super::*;

    /// A log with whole writes of one piece each.
    fn whole(writes: usize) -> Vec<u8> {
        let covered = [&[FULL][..], b"a write"].concat();
        let masked = crc32c::crc32c(&covered).rotate_right(15).wrapping_add(CRC_MASK_DELTA);
        [&masked.to_le_bytes()[..], &7_u16.to_le_bytes(), &covered].concat().repeat(writes)
    }

    #[test]
    fn an_emptied_log_is_accepted_only_after_older_ones_that_are_whole() {
        let dir = tempfile::tempdir().unwrap();
        let format = |emptied_log| Format {
            version: 2,
            store_id: Uuid::nil(),
            initialized: true,
            newest_log: 16,
            emptied_log,
        };
        let check = |older: &[u8], newest: &[u8], emptied| {
            fs::write(dir.path().join("000011.log"), older).unwrap();
            fs::write(dir.path().join("000016.log"), newest).unwrap();
            check(dir.path(), &format(emptied)).map(|repair| repair.is_none())
        };
        let (older, cut) = (whole(3), whole(3).split_last().unwrap().1.to_vec());
        assert!(check(&older, &whole(1), 0).unwrap());
        assert!(check(&older, &[], 16).unwrap());
        for (older, newest, emptied) in
            [(&older, vec![], 0), (&older, vec![], 11), (&cut, vec![], 16), (&cut, whole(1), 16)]
        {
            assert!(check(older, &newest, emptied).is_err(), "{} {emptied}", older.len());
        }
    }
}

//! Checks the write-ahead log before `RocksDB` replays it.
//!
//! `RocksDB` treats a record whose length runs past the end of the file as a
//! torn final write and drops it with everything after it. Damage to a length
//! field looks the same, so acknowledged events could disappear silently. Each
//! write is synced before the next begins, so nothing valid can follow a write
//! that was really torn. If something does, the log is damaged.

use std::fs;
use std::path::{Path, PathBuf};

use crate::StoreError;

const BLOCK: usize = 32 * 1024;
const HEADER: usize = 7;
const FIRST: u8 = 2;
const MIDDLE: u8 = 3;
const LAST: u8 = 4;
const CRC_MASK_DELTA: u32 = 0xA282_EAD8;

/// The type and end of the valid record at `at`, if there is one. The layout is a masked
/// CRC-32C (4 bytes), the payload length (2), the type (1) and the payload. The
/// CRC covers the type and payload. Records never cross a block boundary.
fn record(log: &[u8], at: usize) -> Option<(u8, usize)> {
    let block_end = (at / BLOCK + 1) * BLOCK;
    let &[c0, c1, c2, c3, low, high, kind] = log.get(at..at + HEADER)?.first_chunk::<HEADER>()?;
    let end = at + HEADER + usize::from(u16::from_le_bytes([low, high]));
    // The types this configuration writes. All are control characters, which
    // JSON escapes, so stored text cannot imitate a record.
    if !matches!(kind, 1..=4 | 9 | 10) || end > block_end {
        return None;
    }
    let crc = crc32c::crc32c(log.get(at + HEADER - 1..end)?);
    let masked = crc.rotate_right(15).wrapping_add(CRC_MASK_DELTA);
    (masked == u32::from_le_bytes([c0, c1, c2, c3])).then_some((kind, end))
}

/// Reads one log. Returns whether it ends with a whole write, and the number of
/// valid records, or `None` if a valid record follows an invalid or missing one.
fn scan(log: &[u8]) -> Option<(bool, usize)> {
    let (mut at, mut records, mut unfinished) = (0, 0, false);
    loop {
        // A block's last few bytes are padding when no header fits in them.
        if BLOCK - at % BLOCK < HEADER {
            at = (at / BLOCK + 1) * BLOCK;
        }
        if at >= log.len() {
            return Some((!unfinished, records));
        }
        let Some((kind, end)) = record(log, at) else {
            let resumes = (at + 1..log.len()).any(|later| record(log, later).is_some());
            return (!resumes).then_some((false, records));
        };
        // A large write is split into a first, any middle and a last piece.
        let continues = matches!(kind, MIDDLE | LAST);
        if continues != unfinished {
            return None;
        }
        unfinished = matches!(kind, FIRST | MIDDLE);
        (at, records) = (end, records + 1);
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

/// The number of the log that receives writes, or zero without one.
pub fn newest(database: &Path) -> Result<u64, StoreError> {
    Ok(logs(database)?.last().map_or(0, |(number, _)| *number))
}

/// Refuses a database whose log was damaged anywhere before its final write,
/// which may be in an earlier file than the newest one. `acknowledged` is the
/// newest log known to hold an acknowledged write. Only a newer one replaces it.
pub fn check(database: &Path, acknowledged: u64) -> Result<(), StoreError> {
    const DAMAGED: StoreError = StoreError::Inconsistent("the write-ahead log is damaged");
    if !database.try_exists()? {
        return Ok(());
    }
    if newest(database)? < acknowledged {
        return Err(StoreError::Inconsistent("the write-ahead log is missing"));
    }
    let mut ended = false;
    for (_, path) in logs(database)? {
        let (complete, records) = scan(&fs::read(path)?).ok_or(DAMAGED)?;
        if ended && records > 0 {
            return Err(DAMAGED);
        }
        ended |= !complete;
    }
    Ok(())
}

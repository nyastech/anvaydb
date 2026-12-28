//! Files that are hashed on their way to the disk and back.

use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

use anvay_storage::Section;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::ExportError;
use crate::error::damaged;

/// Far more than an event can have. A damaged file must not fill the memory.
const LONGEST_LINE: u64 = 64 * 1024 * 1024;

/// One file of an export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub path: String,
    pub records: u64,
    pub bytes: u64,
    pub sha256: String,
}

pub fn path_of(section: Section) -> String {
    format!("{}.jsonl", section.name())
}

pub fn to_hex(hash: &[u8]) -> String {
    hash.iter().fold(String::with_capacity(2 * hash.len()), |mut text, byte| {
        // Writing to a string cannot fail.
        let _ = write!(text, "{byte:02x}");
        text
    })
}

/// Whether a path leads to this open file, and not to another in its place.
fn is_at(path: &Path, file: &File) -> io::Result<bool> {
    let (now, made) = (std::fs::symlink_metadata(path)?, file.metadata()?);
    Ok((now.dev(), now.ino()) == (made.dev(), made.ino()))
}

/// The folder that an export is written to, and what it has made there.
pub struct Target<'a> {
    pub path: &'a Path,
    pub is_new: bool,
    /// Open until the end, or a file of somebody else could get the number of one that is gone.
    made: Vec<(PathBuf, File)>,
}

impl<'a> Target<'a> {
    pub const fn new(path: &'a Path, is_new: bool) -> Self {
        Self { path, is_new, made: Vec::new() }
    }

    /// Creates a file that only this user can read. One that is there already stays as it is.
    pub fn create(&mut self, name: &str) -> io::Result<File> {
        let path = self.path.join(name);
        let file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?;
        // Known before anything can fail, or nothing would remove it.
        let other = file.try_clone();
        self.made.push((path, file));
        other
    }

    /// Removes what was made, the last first, and nothing that somebody else has put there. If
    /// that fails, there is still no manifest, or a torn one, so that nothing imports it.
    pub fn clear(self) {
        for (path, file) in self.made.iter().rev() {
            if is_at(path, file).unwrap_or(false) {
                let _ = std::fs::remove_file(path);
            }
        }
        if self.is_new {
            // Only if nothing is in it.
            let _ = std::fs::remove_dir(self.path);
        }
    }
}

/// Opens a file of an export. A pipe or a device could keep an import waiting, and a link could
/// lead out of the export.
pub fn open(path: &Path) -> Result<File, ExportError> {
    let no_file = || damaged(format!("{} is not a plain file", path.display()));
    if !std::fs::symlink_metadata(path)?.is_file() {
        return Err(no_file());
    }
    // Somebody may have put something else there since, so this does not wait for a pipe or follow
    // a link, and looks at what it really opened.
    let flags = libc::O_NONBLOCK | libc::O_NOFOLLOW;
    let file = OpenOptions::new().read(true).custom_flags(flags).open(path)?;
    if file.metadata()?.is_file() { Ok(file) } else { Err(no_file()) }
}

/// Whether a path is in a folder or is that folder, also if it does not exist yet.
///
/// # Errors
/// Fails if the folder does not exist.
pub fn is_within(path: &Path, folder: &Path) -> io::Result<bool> {
    let mut real = PathBuf::new();
    for part in std::path::absolute(path)?.components() {
        if part == Component::ParentDir {
            real.pop();
        } else {
            real.push(part);
            // Follows each link that is there, before anything goes up from it.
            real = real.canonicalize().unwrap_or(real);
        }
    }
    Ok(real.starts_with(folder.canonicalize()?))
}

/// Writes lines, and knows their hash.
pub struct Lines {
    file: BufWriter<File>,
    hash: Sha256,
    entry: Entry,
}

impl Lines {
    pub fn create(target: &mut Target<'_>, section: Section) -> io::Result<Self> {
        let path = path_of(section);
        let file = BufWriter::new(target.create(&path)?);
        let entry = Entry { path, records: 0, bytes: 0, sha256: String::new() };
        Ok(Self { file, hash: Sha256::new(), entry })
    }

    pub fn write(&mut self, mut line: Vec<u8>) -> io::Result<()> {
        line.push(b'\n');
        if line.len() as u64 > LONGEST_LINE {
            return Err(io::Error::other("a record is too long to be imported again"));
        }
        self.hash.update(&line);
        self.entry.records += 1;
        self.entry.bytes += line.len() as u64;
        self.file.write_all(&line)
    }

    /// Ends once all is on the disk.
    pub fn end(self) -> io::Result<Entry> {
        let Self { file, hash, mut entry } = self;
        file.into_inner().map_err(io::IntoInnerError::into_error)?.sync_all()?;
        entry.sha256 = to_hex(&hash.finalize());
        Ok(entry)
    }
}

/// Passes each line, without its end and with its number, to `each`. Fails afterwards if
/// the file is not the one that the entry describes.
pub fn read(
    folder: &Path, entry: &Entry, mut each: impl FnMut(u64, &[u8]) -> Result<(), ExportError>,
) -> Result<(), ExportError> {
    let changed = || damaged(format!("{} is not as it was", entry.path));
    let mut file = BufReader::with_capacity(1024 * 1024, open(&folder.join(&entry.path))?);
    let (mut hash, mut line) = (Sha256::new(), Vec::new());
    let (mut records, mut bytes) = (0, 0);
    loop {
        line.clear();
        let read = file.by_ref().take(LONGEST_LINE).read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        hash.update(&line);
        records += 1;
        bytes += read as u64;
        // Also if it is longer than what was written, so that its end is never searched for.
        if line.pop() != Some(b'\n') || bytes > entry.bytes {
            return Err(changed());
        }
        each(records, &line)?;
    }
    let is_same = (records, bytes) == (entry.records, entry.bytes)
        && to_hex(&hash.finalize()) == entry.sha256;
    if is_same { Ok(()) } else { Err(changed()) }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn v12a_07_a_file_in_the_place_of_another_stays() {
        let folder = tempfile::tempdir().unwrap();
        let at = |name: &str| folder.path().join(name);
        let mut target = Target::new(folder.path(), true);
        drop(target.create("grants.jsonl").unwrap());
        drop(target.create("events.jsonl").unwrap());
        drop(target.create("changes.jsonl").unwrap());
        std::fs::rename(at("grants.jsonl"), at("moved")).unwrap();
        std::fs::remove_file(at("changes.jsonl")).unwrap();
        for name in ["grants.jsonl", "changes.jsonl"] {
            std::fs::write(at(name), "mine").unwrap();
        }
        target.clear();
        for name in ["grants.jsonl", "changes.jsonl"] {
            assert_eq!(std::fs::read(at(name)).unwrap(), b"mine");
        }
        assert!(at("moved").exists() && !at("events.jsonl").exists());
    }
}

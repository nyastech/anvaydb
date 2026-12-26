//! Index generations on disk, and the file that names the live one.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anvay_storage::create_private;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Raise it when the layout of an index changes.
const FORMAT: u32 = 1;
/// Raise it when text is split differently.
const ANALYZER: u32 = 1;
const LIVE: &str = "LIVE";
const OWNER: &str = "OWNER";

/// Who made a generation, and how.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Maker {
    format: u32,
    analyzer: u32,
    store: Uuid,
}

#[derive(Serialize, Deserialize)]
struct Live {
    maker: Maker,
    generation: Uuid,
}

/// The folder that holds a store's generations.
pub struct Folder {
    root: PathBuf,
    maker: Maker,
}

fn write_synced(path: &Path, record: &impl Serialize) -> io::Result<()> {
    let mut file = File::create(path)?;
    file.write_all(&serde_json::to_vec(record)?)?;
    file.sync_all()
}

fn read<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn remove(path: &Path) -> io::Result<()> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_name() == OWNER {
            continue;
        }
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    File::open(path)?.sync_all()?;
    fs::remove_dir_all(path)
}

impl Folder {
    pub fn new(data_dir: &Path, store: Uuid) -> Self {
        let maker = Maker { format: FORMAT, analyzer: ANALYZER, store };
        Self { root: data_dir.join("index").join("text"), maker }
    }

    pub fn path(&self, generation: Uuid) -> PathBuf {
        self.root.join(generation.simple().to_string())
    }

    /// The live generation, if this version of the server made it for this store.
    /// Any damage to the file means there is none.
    pub fn live(&self) -> Option<Uuid> {
        let live: Live = read(&self.root.join(LIVE))?;
        (live.maker == self.maker).then_some(live.generation)
    }

    /// Makes an empty folder for a new generation.
    pub fn start(&self) -> io::Result<Uuid> {
        let generation = Uuid::now_v7();
        let path = self.path(generation);
        // The index holds the words of every tenant.
        create_private(&path).map_err(io::Error::other)?;
        if let Err(error) = write_synced(&path.join(OWNER), &self.maker) {
            // Without its owner's name it would never be cleaned up.
            let _ = fs::remove_dir_all(&path);
            return Err(error);
        }
        Ok(generation)
    }

    /// Makes a complete generation the live one, in one step.
    pub fn publish(&self, generation: Uuid) -> io::Result<()> {
        // The generation's own name must be durable before anything refers to it.
        File::open(self.path(generation))?.sync_all()?;
        File::open(&self.root)?.sync_all()?;
        let next = self.root.join("LIVE.next");
        write_synced(&next, &Live { maker: self.maker, generation })?;
        fs::rename(next, self.root.join(LIVE))?;
        File::open(&self.root)?.sync_all()
    }

    /// Removes a generation. The owner's name goes last, or what a crash leaves behind
    /// would never be cleaned up.
    pub fn remove(&self, generation: Uuid) -> io::Result<()> {
        remove(&self.path(generation))
    }

    /// Makes the removal of files from a generation durable.
    pub fn sync(&self, generation: Uuid) -> io::Result<()> {
        File::open(self.path(generation))?.sync_all()
    }

    /// Removes this store's other generations for good. Folders that it did not make, or
    /// cannot tell, are left alone.
    pub fn clean(&self, keep: Option<Uuid>) -> io::Result<()> {
        let keep = keep.map(|generation| self.path(generation));
        let entries = match fs::read_dir(&self.root) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            entries => entries?,
        };
        for entry in entries {
            let path = entry?.path();
            let owner = read::<Maker>(&path.join(OWNER));
            if Some(&path) != keep.as_ref()
                && owner.is_some_and(|owner| owner.store == self.maker.store)
            {
                remove(&path)?;
            }
        }
        File::open(&self.root)?.sync_all()
    }
}

//! Index generations on disk, and the file that names the live one.

use std::fs::{self, File, FileType};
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

/// Who made the folder. Nothing if it has no such record, or one that cannot be read.
fn owner(path: &Path) -> Option<Maker> {
    read(&path.join(OWNER))
}

fn is_empty(path: &Path) -> io::Result<bool> {
    Ok(fs::read_dir(path)?.next().is_none())
}

fn remove(path: &Path, maker: &Maker) -> io::Result<()> {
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
    fs::remove_file(path.join(OWNER))?;
    fs::remove_dir(path).inspect_err(|_| {
        // Something still wrote into it. The next attempt has to know it again.
        let _ = write_synced(&path.join(OWNER), maker);
    })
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
        remove(&self.path(generation), &self.maker)
    }

    /// Makes the removal of files from a generation durable.
    pub fn sync(&self, generation: Uuid) -> io::Result<()> {
        File::open(self.path(generation))?.sync_all()
    }

    /// Removes this store's other generations for good. Folders of another store, or with
    /// other names, are left alone. It removes as many as it can.
    ///
    /// # Errors
    /// Fails if one is left, or may be: nobody knows whose texts a generation without a
    /// readable owner has.
    pub fn clean(&self, keep: Option<Uuid>) -> io::Result<()> {
        let keep = keep.map(|generation| self.path(generation));
        let entries = match fs::read_dir(&self.root) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            entries => entries?,
        };
        let mut cleaned = Ok(());
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if Some(&path) != keep.as_ref() {
                let one = entry.file_type().and_then(|kind| self.clean_one(&path, kind));
                let one = one.map_err(|error| {
                    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
                });
                cleaned = cleaned.and(one);
            }
        }
        File::open(&self.root)?.sync_all()?;
        cleaned
    }

    /// `kind` is that of the entry itself, not of what it may link to.
    fn clean_one(&self, path: &Path, kind: FileType) -> io::Result<()> {
        let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
        let is_generation = Uuid::try_parse(name).is_ok();
        if !kind.is_dir() {
            // Following it could empty the live generation, or a folder elsewhere.
            let link = kind.is_symlink() && is_generation;
            return if link { Err(io::Error::other("it is a link")) } else { Ok(()) };
        }
        match owner(path) {
            Some(owner) if owner.store == self.maker.store => remove(path, &self.maker),
            Some(_) => Ok(()),
            None if !is_generation => Ok(()),
            // Making or removing one was cut short.
            None if is_empty(path)? => fs::remove_dir(path),
            None => Err(io::Error::other("its owner cannot be read")),
        }
    }
}

//! Where the three places are, and whether they are apart.

use std::path::{Component, Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use thiserror::Error;

use crate::place::Place;

/// How long a disk may take to tell what is a link.
const ANSWER: Duration = Duration::from_secs(5);

/// What is wrong with the settings. It never has a key in it.
#[derive(Debug, Error)]
pub enum SettingsError {
    #[error("the {0} must be a folder, as in file:///path, or a bucket, as in s3://bucket/prefix")]
    Address(&'static str),
    #[error("the {0} needs keys and a region of its own")]
    Keys(&'static str),
    #[error("the {0} has keys both in a file and in the environment")]
    KeysTwice(&'static str),
    #[error("the {0} must use https unless it is on this machine")]
    Plain(&'static str),
    #[error("the {0} cannot be set up")]
    Client(&'static str),
    #[error("the {0} and the {1} must be apart, with neither inside the other")]
    Together(&'static str, &'static str),
    #[error("a ledger needs a mark and a mark needs a ledger, and backups need both")]
    Incomplete,
}

/// The access to one S3 bucket.
#[derive(Default, Clone)]
pub struct Keys {
    pub id: Option<String>,
    pub secret: Option<String>,
    pub token: Option<String>,
    /// Has the three above instead, as AWS writes them in JSON. It is read again for each request,
    /// so it can be replaced while the server runs.
    pub file: Option<PathBuf>,
    pub region: Option<String>,
    /// For a service other than the one of Amazon.
    pub endpoint: Option<String>,
}

/// An address and the keys for it.
pub type Address = (String, Keys);

/// The addresses as they were given.
#[derive(Default)]
pub struct Urls {
    pub backup: Option<Address>,
    pub ledger: Option<Address>,
    pub mark: Option<Address>,
}

/// Three places that are apart, as far as can be told from here.
pub struct Places {
    pub(crate) backup: Option<Place>,
    pub(crate) ledger: Place,
    pub(crate) mark: Place,
}

impl Places {
    /// Checks the settings, without contacting any place. Returns nothing if there are none.
    ///
    /// # Errors
    /// Fails if an address is wrong or missing, or places are not apart from each other
    /// and from the data directory.
    pub fn new(urls: Urls, data_dir: &Path) -> Result<Option<Self>, SettingsError> {
        let place = |name, address: Option<Address>| {
            address.map(|(url, keys)| Place::new(name, &url, keys)).transpose()
        };
        let backup = place("place for checkpoints", urls.backup)?;
        let ledger = place("place for the ledger", urls.ledger)?;
        let mark = place("place for the mark", urls.mark)?;
        let (ledger, mark) = match (ledger, mark, &backup) {
            (None, None, None) => return Ok(None),
            (Some(ledger), Some(mark), _) => (ledger, mark),
            _ => return Err(SettingsError::Incomplete),
        };
        let places = Self { backup, ledger, mark };
        places.check(data_dir)?;
        Ok(Some(places))
    }

    /// Whether checkpoints are to be made.
    #[must_use]
    pub const fn has_backup(&self) -> bool {
        self.backup.is_some()
    }

    fn check(&self, data_dir: &Path) -> Result<(), SettingsError> {
        let data_dir = real(data_dir);
        let all: Vec<&Place> = self.backup.iter().chain([&self.ledger, &self.mark]).collect();
        for (at, place) in all.iter().enumerate() {
            if place.folder().is_some_and(|folder| nested(&real(folder), &data_dir)) {
                return Err(SettingsError::Together(place.name(), "data directory"));
            }
            for other in all.iter().skip(at + 1) {
                if place.overlaps(other) {
                    return Err(SettingsError::Together(place.name(), other.name()));
                }
            }
        }
        Ok(())
    }
}

pub fn nested(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// The path without links, also if its last parts do not exist yet. If a disk does not
/// answer, it is the path as it was given, since a server has to start without it.
pub fn real(path: &Path) -> PathBuf {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    let (found, answer) = mpsc::channel();
    let given = path.clone();
    thread::spawn(move || found.send(without_links(given)));
    answer.recv_timeout(ANSWER).unwrap_or(path)
}

fn without_links(path: PathBuf) -> PathBuf {
    for (missing, folder) in path.ancestors().enumerate() {
        if let Ok(found) = folder.canonicalize() {
            let parts = path.components().count();
            let rest = path.components().skip(parts - missing);
            // `..` just takes back what does not exist yet. What comes after that can be there
            // again. A link to what does not exist stays as it is.
            return rest.fold(found, |mut path, part| {
                if part == Component::ParentDir {
                    path.pop();
                    return path;
                }
                path.push(part);
                path.canonicalize().unwrap_or(path)
            });
        }
    }
    path
}

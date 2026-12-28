//! What an export has, and in which version of the format.

use std::collections::BTreeSet;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::path::Path;

use anvay_core::{Principal, Timestamp};
use anvay_storage::{Section, VectorSpace};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::ExportError;
use crate::error::{damaged, refused};
use crate::files::{Entry, Target, open, path_of, to_hex};

/// Rises with every change of the files that an earlier build would misread.
pub const VERSION: u32 = 1;
const FORMAT: &str = "anvaydb-export";
/// Enough for a million identities. A forged one must not fill the memory.
const MOST_BYTES: u64 = 256 * 1024 * 1024;
const NAME: &str = "manifest.json";
/// As `sha256sum` writes it.
const SUM: &str = "manifest.sha256";

/// Written last, so that an export without it never ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub format: String,
    pub version: u32,
    /// The version of the server that made it.
    pub server: String,
    pub exported_at: Timestamp,
    pub store_id: Uuid,
    pub tenant: Uuid,
    /// Everyone whom the records name, for a map to other names.
    pub identities: BTreeSet<Principal>,
    /// The models that the store had vectors of. The vectors are not exported.
    pub vector_models: Vec<VectorSpace>,
    pub files: Vec<Entry>,
}

/// All that an older build can rely on in a newer one.
#[derive(Deserialize)]
struct Start {
    format: String,
    version: u32,
}

/// Reads a small file, and fails if it is larger.
fn read_up_to(path: &Path, most: u64) -> Result<Vec<u8>, ExportError> {
    let mut bytes = Vec::new();
    open(path)?.take(most + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > most {
        return Err(damaged(format!("{} is too large", path.display())));
    }
    Ok(bytes)
}

fn sum_of(bytes: &[u8]) -> String {
    format!("{}  {NAME}\n", to_hex(&Sha256::digest(bytes)))
}

impl Manifest {
    pub(crate) fn new(
        store_id: Uuid, tenant: Uuid, exported_at: Timestamp, vector_models: Vec<VectorSpace>,
    ) -> Self {
        Self {
            format: FORMAT.to_owned(),
            version: VERSION,
            server: env!("CARGO_PKG_VERSION").to_owned(),
            exported_at,
            store_id,
            tenant,
            identities: BTreeSet::new(),
            vector_models,
            files: Vec::new(),
        }
    }

    pub(crate) fn write(&self, target: &mut Target<'_>) -> Result<(), ExportError> {
        let mut bytes = serde_json::to_vec_pretty(self).map_err(std::io::Error::from)?;
        bytes.push(b'\n');
        if bytes.len() as u64 > MOST_BYTES {
            return Err(refused("the store has too many identities for a manifest"));
        }
        for (name, bytes) in [(SUM, sum_of(&bytes).as_bytes()), (NAME, &bytes)] {
            let mut file = target.create(name)?;
            file.write_all(bytes)?;
            file.sync_all()?;
        }
        Ok(())
    }

    /// Reads the manifest of an export, and checks that the folder has exactly its files.
    /// Their contents are not looked at.
    ///
    /// # Errors
    /// Fails if it is damaged, or of a version that this build does not read.
    pub fn read(folder: &Path) -> Result<Self, ExportError> {
        let bytes = match read_up_to(&folder.join(NAME), MOST_BYTES) {
            Err(ExportError::Io(error)) if error.kind() == ErrorKind::NotFound => {
                return Err(damaged("it has no manifest, so it never ended"));
            }
            bytes => bytes?,
        };
        let unreadable = |_| damaged("the manifest cannot be read");
        // First, since all else can differ in a newer version, also how it is protected.
        let Start { format, version } = serde_json::from_slice(&bytes).map_err(unreadable)?;
        if format != FORMAT {
            return Err(damaged("this is no export of AnvayDB"));
        }
        if version != VERSION {
            return Err(ExportError::Version { found: version, supported: VERSION });
        }
        let sum = sum_of(&bytes);
        let found = read_up_to(&folder.join(SUM), sum.len() as u64);
        if found.ok().as_deref() != Some(sum.as_bytes()) {
            return Err(damaged("the manifest is not as it was"));
        }
        let manifest: Self = serde_json::from_slice(&bytes).map_err(unreadable)?;
        manifest.check_names(folder)?;
        Ok(manifest)
    }

    fn check_names(&self, folder: &Path) -> Result<(), ExportError> {
        let named = self.files.iter().map(|entry| entry.path.as_str());
        if !named.eq(Section::ALL.map(path_of).iter().map(String::as_str)) {
            return Err(damaged("the manifest names other files"));
        }
        let mut expected: BTreeSet<String> = Section::ALL.map(path_of).into();
        expected.extend([NAME.to_owned(), SUM.to_owned()]);
        for entry in fs::read_dir(folder)? {
            let name = entry?.file_name();
            if !name.to_str().is_some_and(|name| expected.remove(name)) {
                return Err(damaged(format!("{} does not belong to it", name.display())));
            }
        }
        expected.pop_first().map_or(Ok(()), |name| Err(damaged(format!("{name} is missing"))))
    }
}

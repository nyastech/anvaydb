//! Other names for those whom an export names.

use std::collections::{BTreeMap, BTreeSet};

use anvay_core::{Principal, UniqueMap};

use crate::ExportError;
use crate::error::{damaged, refused};

/// Which identities get another name. All others keep theirs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Identities(BTreeMap<Principal, Principal>);

fn kind(identity: &Principal) -> &str {
    identity.as_str().split_once(':').map_or("", |(kind, _)| kind)
}

impl Identities {
    /// Reads a JSON object with the new name for each old one.
    ///
    /// # Errors
    /// Fails if it is something else, or names one twice.
    pub fn parse(json: &[u8]) -> Result<Self, ExportError> {
        let names: UniqueMap = serde_json::from_slice(json).map_err(|error| {
            refused(format!("the identities must be a JSON object of old and new names: {error}"))
        })?;
        let parse = |name: &str| {
            Principal::parse(name).map_err(|error| refused(format!("{name:?}: {error}")))
        };
        let pairs = names.0.iter().map(|(old, new)| Ok((parse(old)?, parse(new)?)));
        pairs.collect::<Result<_, _>>().map(Self)
    }

    /// Makes sure that nobody becomes somebody else, or two of them the same one: votes of
    /// two reviewers would count as one, and what a person approved would be a program's.
    pub(crate) fn check(&self, all: &BTreeSet<Principal>) -> Result<(), ExportError> {
        for (old, new) in &self.0 {
            if !all.contains(old) {
                return Err(refused(format!("the export does not name {}", old.as_str())));
            }
            if kind(old) != kind(new) {
                let (old, new) = (old.as_str(), new.as_str());
                return Err(refused(format!("{old} cannot become {new}, which is another kind")));
            }
        }
        let mut taken = BTreeSet::new();
        for old in all {
            let new = self.0.get(old).unwrap_or(old);
            if !taken.insert(new) {
                return Err(refused(format!("two identities would become {}", new.as_str())));
            }
        }
        Ok(())
    }

    pub(crate) fn rename(
        &self, all: &BTreeSet<Principal>, identity: &mut Principal,
    ) -> Result<(), ExportError> {
        if !all.contains(identity) {
            return Err(damaged(format!("the manifest does not name {}", identity.as_str())));
        }
        if let Some(new) = self.0.get(identity) {
            identity.clone_from(new);
        }
        Ok(())
    }
}

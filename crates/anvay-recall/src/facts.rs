//! Facts of one scope that match a query.

use anvay_core::{Claim, ScopePath, Timestamp, Version};
use anvay_index::Unavailable;
use anvay_storage::Identity;
use serde_json::Value;
use uuid::Uuid;

use crate::{Question, Recall, RecallError, SPARE};

/// One value of a claim that is valid and known now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundFact {
    pub claim_id: Uuid,
    pub claim: Claim,
    pub revision: u64,
    pub version: Version,
    /// The whole fact in one line.
    pub text: String,
}

pub struct Facts {
    pub found: Vec<FoundFact>,
    /// Of their texts.
    pub bytes: usize,
    pub up_to_date: bool,
}

fn describe(claim: &Claim, value: &Value) -> String {
    let Claim { subject, predicate, qualifiers } = claim;
    let value = value.as_str().map_or_else(|| value.to_string(), str::to_owned);
    let qualifiers: Vec<_> =
        qualifiers.iter().map(|(name, value)| format!("{name}: {value}")).collect();
    let end =
        if qualifiers.is_empty() { String::new() } else { format!(" ({})", qualifiers.join(", ")) };
    format!("{subject}, {predicate}: {value}{end}")
}

impl Recall {
    /// A fact that does not fit is left out, since a part of a value would be
    /// another value.
    pub(crate) fn facts(
        &self, identity: &Identity, scope: &ScopePath, question: &Question<'_>, budget: usize,
        clock: impl Fn() -> Timestamp,
    ) -> Result<Facts, RecallError> {
        let limit = question.facts;
        let mut facts = Facts { found: Vec::new(), bytes: 0, up_to_date: true };
        if limit == 0 {
            return Ok(facts);
        }
        let tenant = identity.tenant();
        // Read before the search, which may already see more than this.
        let position = self.index.position(tenant).ok_or(Unavailable)?;
        let changed = self.store.facts_changed_after(tenant, scope, position)?;
        let hits = self.index.search_facts(tenant, scope, question.text, limit + SPARE)?;
        let hits = hits.into_iter().map(|hit| (hit.event_id, hit.revision));
        let unchanged = self.store.recall_facts(identity, scope, hits, clock, |state| {
            for version in state.versions {
                let text = describe(&state.claim, &version.value);
                if facts.found.len() == limit || facts.bytes + text.len() > budget {
                    continue;
                }
                facts.bytes += text.len();
                let (claim_id, claim, revision) =
                    (state.claim_id, state.claim.clone(), state.revision);
                facts.found.push(FoundFact { claim_id, claim, revision, version, text });
            }
            facts.found.len() < limit
        })?;
        facts.up_to_date = unchanged && !changed;
        Ok(facts)
    }
}

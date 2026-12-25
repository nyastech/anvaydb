//! Facts of one scope that match a query.

use anvay_core::{Claim, ScopePath, Timestamp, Version};
use anvay_index::Unavailable;
use anvay_storage::{ClaimState, Identity};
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
    /// Facts that match may have been left out.
    pub more: bool,
}

/// Most candidates are read. More are taken only if too few of the first hold now.
const MOST_CANDIDATES: usize = 1_000;
/// Of one claim, so that guesses cannot crowd out everything else.
const MOST_UNVERIFIED: usize = 2;

/// In one line, whatever the value is, so that it cannot look like another fact.
fn describe(claim: &Claim, Version { value, verified, .. }: &Version) -> String {
    let Claim { subject, predicate, qualifiers } = claim;
    let plain = value.as_str().filter(|text| !text.contains(char::is_control));
    let value = plain.map_or_else(|| value.to_string(), str::to_owned);
    let mark = if *verified { "" } else { "Unverified: " };
    let qualifiers: Vec<_> =
        qualifiers.iter().map(|(name, value)| format!("{name}: {value}")).collect();
    let end =
        if qualifiers.is_empty() { String::new() } else { format!(" ({})", qualifiers.join(", ")) };
    format!("{mark}{subject}, {predicate}: {value}{end}")
}

impl Recall {
    /// A fact that does not fit is left out, since a part of a value would be
    /// another value.
    pub(crate) fn facts(
        &self, identity: &Identity, scope: &ScopePath, question: &Question<'_>, budget: usize,
        clock: impl Fn() -> Timestamp,
    ) -> Result<Facts, RecallError> {
        let mut facts = Facts { found: Vec::new(), bytes: 0, up_to_date: true, more: false };
        if question.facts == 0 {
            return Ok(facts);
        }
        for most in [question.facts + SPARE, MOST_CANDIDATES] {
            let all;
            (facts, all) = self.facts_among(most, identity, scope, question, budget, &clock)?;
            if all || facts.more {
                return Ok(facts);
            }
        }
        facts.more = true;
        Ok(facts)
    }

    /// The facts among the first candidates, and whether these were all.
    fn facts_among(
        &self, most: usize, identity: &Identity, scope: &ScopePath, question: &Question<'_>,
        budget: usize, clock: impl Fn() -> Timestamp,
    ) -> Result<(Facts, bool), RecallError> {
        let limit = question.facts;
        let mut facts = Facts { found: Vec::new(), bytes: 0, up_to_date: true, more: false };
        let tenant = identity.tenant();
        // Read before the search, which may already see more than this.
        let position = self.index.position(tenant).ok_or(Unavailable)?;
        let changed = self.store.facts_changed_after(tenant, scope, position)?;
        let hits = self.index.search_facts(tenant, scope, question.text, most)?;
        let all = hits.len() < most;
        let hits = hits.into_iter().map(|hit| (hit.event_id, hit.revision));
        let mut left_out = false;
        let recalled = self.store.recall_facts(identity, scope, hits, clock, |state| {
            let ClaimState { claim_id, claim, revision, versions, .. } = state;
            let (verified, mut others): (Vec<_>, Vec<_>) =
                versions.into_iter().partition(|version| version.verified);
            left_out |= others.len() > MOST_UNVERIFIED;
            others.reverse();
            for version in verified.into_iter().chain(others.into_iter().take(MOST_UNVERIFIED)) {
                if facts.found.len() == limit {
                    return false;
                }
                let text = describe(&claim, &version);
                if facts.bytes + text.len() > budget {
                    left_out = true;
                    continue;
                }
                facts.bytes += text.len();
                let claim = claim.clone();
                facts.found.push(FoundFact { claim_id, claim, revision, version, text });
            }
            true
        })?;
        facts.up_to_date = recalled.unchanged && !changed;
        facts.more = left_out || !recalled.finished;
        Ok((facts, all))
    }
}

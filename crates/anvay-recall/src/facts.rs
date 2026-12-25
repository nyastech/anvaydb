//! Facts of one scope that match a query.

use anvay_core::{Claim, ScopePath, Timestamp, Version, breaks_or_controls};
use anvay_index::Unavailable;
use anvay_storage::{ClaimState, Identity};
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
    /// Facts that match may have been left out.
    pub more: bool,
}

/// Most candidates are read. More are taken only if too few of the first hold now.
const MOST_CANDIDATES: usize = 1_000;
/// After this many claims with a verified value that does not fit the text budget, the
/// search ends. Only values too large even without the guesses before them count, or
/// guesses could end it.
const MOST_UNFIT: usize = 10;
/// Of one claim, so that guesses cannot crowd out everything else.
const MOST_UNVERIFIED: usize = 2;

fn escaped(value: &Value) -> String {
    // The breaks that JSON leaves as they are.
    value.to_string().replace('\u{2028}', "\\u2028").replace('\u{2029}', "\\u2029")
}

/// In one line, whatever the value is, so that it cannot look like another fact.
fn describe(claim: &Claim, Version { value, verified, .. }: &Version) -> String {
    let Claim { subject, predicate, qualifiers } = claim;
    let plain = value.as_str().filter(|text| !text.contains(breaks_or_controls));
    let value = plain.map_or_else(|| escaped(value), str::to_owned);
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
            let done;
            (facts, done) = self.facts_among(most, identity, scope, question, budget, &clock)?;
            if done {
                return Ok(facts);
            }
        }
        facts.more = true;
        Ok(facts)
    }

    /// The facts among the first candidates, and whether more candidates cannot add
    /// any. That something was left out here is no reason to stop.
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
        let (mut left_out, mut unfit, mut guessed) = (false, 0, 0);
        let recalled = self.store.recall_facts(identity, scope, hits, clock, |state| {
            let ClaimState { claim_id, claim, revision, versions, .. } = state;
            let (verified, mut others): (Vec<_>, Vec<_>) =
                versions.into_iter().partition(|version| version.verified);
            left_out |= others.len() > MOST_UNVERIFIED;
            others.reverse();
            let mut too_large = false;
            for version in verified.into_iter().chain(others.into_iter().take(MOST_UNVERIFIED)) {
                if facts.found.len() == limit || unfit == MOST_UNFIT {
                    return false;
                }
                let text = describe(&claim, &version);
                if facts.bytes + text.len() > budget {
                    left_out = true;
                    too_large |= version.verified && facts.bytes - guessed + text.len() > budget;
                    continue;
                }
                facts.bytes += text.len();
                guessed += if version.verified { 0 } else { text.len() };
                let claim = claim.clone();
                facts.found.push(FoundFact { claim_id, claim, revision, version, text });
            }
            unfit += usize::from(too_large);
            true
        })?;
        facts.up_to_date = recalled.unchanged && !changed;
        facts.more = left_out || recalled.unreadable || !recalled.finished;
        Ok((facts, all || !recalled.finished))
    }
}

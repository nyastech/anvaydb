//! Beliefs of one scope that match a query and apply to its campaign.

use anvay_core::{Decision, ScopePath, Timestamp, score};
use anvay_index::Unavailable;
use anvay_storage::{Belief, Identity};

use crate::{Question, Recall, RecallError, SPARE};

/// Candidates that are read if too few of the first apply to the campaign.
const MOST_CANDIDATES: usize = 1_000;

/// What reviewers think of one thing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundBelief {
    pub belief: Belief,
    /// Nothing if as many are for it as against it.
    pub decision: Option<Decision>,
    pub approvals: u32,
    pub rejections: u32,
    /// All of it in one line.
    pub text: String,
}

#[derive(Default)]
pub struct Beliefs {
    pub found: Vec<FoundBelief>,
    /// Of their texts.
    pub bytes: usize,
    pub up_to_date: bool,
    pub more: bool,
    pub elsewhere: bool,
}

impl FoundBelief {
    fn new(belief: Belief) -> Self {
        let approvals = belief.reviewers(Decision::Approve);
        let rejections = belief.reviewers(Decision::Reject);
        let decision = belief.decision();
        let says = match decision {
            Some(Decision::Approve) => "approved",
            Some(Decision::Reject) => "rejected",
            None => "reviewers disagree",
        };
        let names: Vec<_> =
            belief.topic.campaign.iter().map(|(name, value)| format!("{name}: {value}")).collect();
        let end = if names.is_empty() { String::new() } else { format!(" ({})", names.join(", ")) };
        let subject = &belief.topic.subject;
        let text = format!("{subject}: {says}, {approvals} for and {rejections} against{end}");
        Self { belief, decision, approvals, rejections, text }
    }

    /// Only orders beliefs. It is not a probability.
    #[must_use]
    pub fn score(&self) -> f64 {
        score(self.approvals.max(self.rejections), self.approvals.min(self.rejections))
    }
}

impl Recall {
    pub(crate) fn beliefs(
        &self, identity: &Identity, scope: &ScopePath, question: &Question<'_>, budget: usize,
        clock: impl Fn() -> Timestamp,
    ) -> Result<Beliefs, RecallError> {
        let mut beliefs = Beliefs { up_to_date: true, ..Beliefs::default() };
        if question.beliefs == 0 {
            return Ok(beliefs);
        }
        for most in [question.beliefs + SPARE, MOST_CANDIDATES] {
            let done;
            (beliefs, done) =
                self.beliefs_among(most, identity, scope, question, budget, &clock)?;
            if done {
                break;
            }
            beliefs.more = true;
        }
        beliefs.found.sort_by(|a, b| b.score().total_cmp(&a.score()));
        Ok(beliefs)
    }

    /// The beliefs among the first candidates, and whether more candidates cannot add any.
    fn beliefs_among(
        &self, most: usize, identity: &Identity, scope: &ScopePath, question: &Question<'_>,
        budget: usize, clock: impl Fn() -> Timestamp,
    ) -> Result<(Beliefs, bool), RecallError> {
        let tenant = identity.tenant();
        // Read before the search, which may already see more than this.
        let position = self.index.position(tenant).ok_or(Unavailable)?;
        let changed = self.store.beliefs_changed_after(tenant, scope, position)?;
        let hits = self.index.search_beliefs(tenant, scope, question.text, most)?;
        let all = hits.len() < most;
        let hits = hits.into_iter().map(|hit| (hit.event_id, hit.revision));
        let mut beliefs = Beliefs::default();
        let mut left_out = false;
        let recalled = self.store.recall_beliefs(
            identity,
            scope,
            hits,
            question.campaign,
            clock,
            |belief| {
                if beliefs.found.len() == question.beliefs {
                    return false;
                }
                let found = FoundBelief::new(belief);
                if found.approvals + found.rejections == 0 {
                    // Whoever judged it has changed their mind since.
                    return true;
                }
                if beliefs.bytes + found.text.len() > budget {
                    left_out = true;
                    return true;
                }
                beliefs.bytes += found.text.len();
                beliefs.found.push(found);
                true
            },
        )?;
        beliefs.up_to_date = recalled.unchanged && !changed;
        beliefs.more = left_out || recalled.unreadable || !recalled.finished;
        beliefs.elsewhere = recalled.elsewhere;
        Ok((beliefs, all || !recalled.finished))
    }
}

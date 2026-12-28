//! Votes, beliefs and policies in an export.

use anvay_core::{Review, ScopePath, Topic};
use rocksdb::WriteBatch;
use uuid::Uuid;

use super::promote::{Support, policies_of, support_key};
use super::{Cast, Head, Placed, Space, head_key, placed_key};
use crate::keys::{BELIEFS, Kind};
use crate::portable::{BeliefRecord, Outlet, PolicyRecord, Record, VoteRecord};
use crate::records::{Change, Event};
use crate::{Store, StoreError};

fn check_belief(record: &BeliefRecord) -> Result<(), StoreError> {
    // A topic that no review can have would never get a vote.
    let topic = Topic::new(&record.subject, &record.campaign)?;
    let is_plain = (&topic.subject, &topic.campaign) == (&record.subject, &record.campaign);
    if is_plain && topic.id(&record.scope) == record.belief_id {
        return Ok(());
    }
    Err(StoreError::Inconsistent("a belief has the ID of another"))
}

impl Outlet<'_> {
    /// How the review in an event counts, or nothing if it has none that does.
    pub(crate) fn vote_of(&self, event: &Event) -> Result<Option<VoteRecord>, StoreError> {
        let Self { store, view, tenant, .. } = *self;
        let placed: Option<Placed> =
            store.get_at(view, BELIEFS, &placed_key(tenant, event.event_id))?;
        let review = Review::read(&event.request, &event.actor).unwrap_or_default();
        let missing = StoreError::Inconsistent("a vote is missing");
        let Some(Placed { belief_id, reviewer: renamed, .. }) = placed else {
            return if review.is_some() { Err(missing) } else { Ok(None) };
        };
        let differ = StoreError::Inconsistent("a vote and the review of its event differ");
        let scope = &event.request.scope;
        let Some(review) = review.filter(|review| review.topic.id(scope) == belief_id) else {
            return Err(differ);
        };
        let space = Space { tenant, scope: &event.request.scope };
        let cast = store.get_at(view, BELIEFS, &space.vote(belief_id, event.event_id))?;
        let cast: Cast = cast.ok_or(missing)?;
        // An import makes the vote from the event again, so it would come to say something else.
        let reviewer = renamed.unwrap_or_else(|| review.reviewer.clone());
        let said = Cast::new(event, &Review { reviewer, ..review });
        if cast != (Cast { replaced: cast.replaced, ..said }) {
            return Err(differ);
        }
        let Cast { reviewer, replaced, .. } = cast;
        self.require(BELIEFS, &head_key(tenant, belief_id), "a belief is missing")?;
        Ok(Some(VoteRecord { reviewer, replaced }))
    }

    pub(crate) fn is_approval(&self, event_id: Uuid) -> Result<bool, StoreError> {
        self.has(BELIEFS, &support_key(self.tenant, event_id))
    }

    /// Fails unless a policy rests on reviews of its belief, and one of them is left. Otherwise
    /// it would go or stay with events that have nothing to do with it.
    fn require_support(&self, belief_id: Uuid, reviews: &[Uuid]) -> Result<(), StoreError> {
        let Self { store, view, tenant, .. } = *self;
        let mut is_supported = false;
        for review in reviews {
            if store.is_erased_at(view, tenant, *review)? {
                continue;
            }
            let placed: Option<Placed> =
                store.get_at(view, BELIEFS, &placed_key(tenant, *review))?;
            if placed.is_none_or(|placed| placed.belief_id != belief_id) {
                return Err(StoreError::Inconsistent("a policy names no review of its belief"));
            }
            is_supported = true;
        }
        if is_supported {
            return Ok(());
        }
        Err(StoreError::Inconsistent("a policy rests on nothing"))
    }

    pub(crate) fn beliefs(&mut self) -> Result<(), StoreError> {
        self.read(BELIEFS, Kind::Belief, |out, key, head: Head| {
            let belief_id = Uuid::from_slice(key).map_err(|_| StoreError::Corrupt)?;
            let Head { scope, topic: Topic { subject, campaign }, sequence } = head;
            let votes = Space { tenant: out.tenant, scope: &scope }.votes(belief_id).into_bytes();
            if !out.has_under(BELIEFS, &votes)? {
                return Err(StoreError::Inconsistent("a belief has no vote"));
            }
            let record = BeliefRecord { belief_id, scope, subject, campaign, sequence };
            check_belief(&record)?;
            out.require_change(sequence, &[Change::Belief { belief_id }])?;
            out.put(Record::Belief(record))
        })?;
        self.read(BELIEFS, Kind::PromotedBy, |out, key, _: bool| {
            let policy = Uuid::from_bytes(*key.last_chunk().ok_or(StoreError::Corrupt)?);
            out.require(
                BELIEFS,
                &support_key(out.tenant, policy),
                "what a policy rests on is missing",
            )
        })?;
        self.read(BELIEFS, Kind::Promotion, |out, key, support: Support| {
            let event_id = Uuid::from_slice(key).map_err(|_| StoreError::Corrupt)?;
            let Support { belief_id, reviews, promoted } = support;
            if promoted.event_id != event_id {
                return Err(StoreError::Inconsistent("a policy is in the place of another"));
            }
            out.require_support(belief_id, &reviews)?;
            let at = out.location(event_id)?;
            let at = at.ok_or(StoreError::Inconsistent("the approval of a policy is missing"))?;
            out.require_revision(promoted.claim_id, promoted.revision, &at.scope)?;
            // Both were stored at once. Else an erasure could take another event with a review.
            if !out.is_replaced(at.sequence)? {
                let approved = Change::Claim { claim_id: promoted.claim_id };
                out.require_change(at.sequence.saturating_add(1), &[approved])?;
            }
            out.put(Record::Policy(PolicyRecord { event_id, belief_id, reviews, promoted }))
        })
    }
}

impl Store {
    /// Whether every review of the tenant that an earlier version stored has a vote.
    pub(crate) fn are_reviews_listed(&self, tenant: Uuid) -> Result<bool, StoreError> {
        Ok(self.are_all_listed()? && !self.has_any(BELIEFS, Kind::UnlistedVotes, tenant)?)
    }

    /// Adds the vote of an imported event, and no belief, which has its own record.
    pub(crate) fn import_vote(
        &self, batch: &mut WriteBatch, tenant: Uuid, event: &Event, vote: Option<&VoteRecord>,
    ) -> Result<(), StoreError> {
        let review = Review::read(&event.request, &event.actor).unwrap_or_default();
        match (review, vote) {
            (Some(review), Some(VoteRecord { reviewer, replaced })) => {
                let is_renamed = review.reviewer != *reviewer;
                let review = Review { reviewer: reviewer.clone(), ..review };
                self.add_vote(batch, tenant, event, &review, *replaced, None)?;
                if is_renamed {
                    // The event still has the earlier name.
                    let mut placed = Placed::of(event, &review);
                    placed.reviewer = Some(reviewer.clone());
                    self.put(batch, BELIEFS, &placed_key(tenant, event.event_id), &placed)?;
                }
                Ok(())
            }
            (None, None) => Ok(()),
            _ => Err(StoreError::Inconsistent("a vote and the review of its event differ")),
        }
    }

    pub(crate) fn import_belief(
        &self, batch: &mut WriteBatch, tenant: Uuid, record: &BeliefRecord,
    ) -> Result<(), StoreError> {
        let BeliefRecord { belief_id, scope, subject, campaign, sequence } = record.clone();
        check_belief(record)?;
        let topic = Topic { subject, campaign };
        let head = Head { scope, topic, sequence };
        self.put(batch, BELIEFS, &head_key(tenant, belief_id), &head)
    }

    pub(crate) fn import_policy(
        &self, batch: &mut WriteBatch, tenant: Uuid, record: PolicyRecord,
    ) -> Result<(), StoreError> {
        let PolicyRecord { event_id, belief_id, reviews, promoted } = record;
        if promoted.event_id != event_id || self.location(tenant, event_id)?.is_none() {
            return Err(StoreError::Inconsistent("a policy names no event"));
        }
        for review in &reviews {
            // As after the purge of an erased one.
            if self.is_erased(tenant, *review)? {
                continue;
            }
            if self.location(tenant, *review)?.is_none() {
                return Err(StoreError::Inconsistent("a policy names no review"));
            }
            let link = policies_of(tenant, *review).fixed(event_id.as_bytes());
            self.put(batch, BELIEFS, &link.into_bytes(), &true)?;
        }
        let support = Support { belief_id, reviews, promoted };
        self.put(batch, BELIEFS, &support_key(tenant, event_id), &support)
    }

    /// Notes the newest change of a belief of this scope.
    pub(crate) fn mark_beliefs(
        &self, batch: &mut WriteBatch, tenant: Uuid, scope: &ScopePath, sequence: u64,
    ) -> Result<(), StoreError> {
        let key = Space { tenant, scope }.under(Kind::NewestBeliefInScope).into_bytes();
        self.put(batch, BELIEFS, &key, &sequence)
    }
}

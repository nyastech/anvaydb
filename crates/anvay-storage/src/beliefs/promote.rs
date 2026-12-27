//! Turning a lesson of one scope into a policy of another, and back.

use std::collections::{BTreeMap, BTreeSet};

use anvay_core::{
    Action, CaptureRequest, Cardinality, Claim, Content, Decision, Fingerprint, InvalidInput,
    Modality, ScopePath, Span, Timestamp,
};
use rocksdb::{Direction, IteratorMode, WriteBatch};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::capture::receipt_key;
use crate::changes::sequence_key;
use crate::facts::{Change, FactRequest};
use crate::keys::{BELIEFS, EVENTS, Key, Kind};
use crate::records::{Event, Receipt};
use crate::{Identity, Store, StoreError};

/// A person's approval of a lesson. All that the target scope learns is in `claim`, `value`
/// and `reason`, which the person writes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Promotion {
    pub belief_id: Uuid,
    /// What the person saw that the reviews say.
    pub decision: Decision,
    pub target: ScopePath,
    pub claim: Claim,
    pub value: Value,
    pub cardinality: Cardinality,
    pub valid: Span,
    pub reason: String,
    pub idempotency_key: Option<String>,
}

/// A policy, as a verified fact and the event that it rests on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Promoted {
    pub event_id: Uuid,
    pub claim_id: Uuid,
    pub revision: Option<u64>,
    pub recorded_at: Timestamp,
    /// True when an earlier identical request already did it.
    #[serde(skip)]
    pub replayed: bool,
}

/// What a policy rests on. Nobody can read this through the target scope.
#[derive(Serialize, Deserialize)]
pub(super) struct Support {
    pub(super) belief_id: Uuid,
    /// The reviews that counted for it when it was approved.
    pub(super) reviews: Vec<Uuid>,
    pub(super) promoted: Promoted,
}

pub(super) fn support_key(tenant: Uuid, event_id: Uuid) -> Vec<u8> {
    Key::tenant(Kind::Promotion, tenant).fixed(event_id.as_bytes()).into_bytes()
}

pub(super) fn policies_of(tenant: Uuid, review: Uuid) -> Key {
    Key::tenant(Kind::PromotedBy, tenant).fixed(review.as_bytes())
}

/// The event that says who approved what, and why.
fn approval(promotion: &Promotion, now: Timestamp) -> CaptureRequest {
    let Promotion { target, claim, value, reason, idempotency_key, .. } = promotion;
    let Claim { subject, predicate, qualifiers } = claim;
    let policy = json!({
        "subject": subject, "predicate": predicate, "qualifiers": qualifiers, "value": value,
    });
    CaptureRequest {
        scope: target.clone(),
        modality: Modality::Feedback,
        content: Content::Json { data: json!({ "policy": policy, "reason": reason }) },
        observed_at: now,
        labels: Vec::new(),
        idempotency_key: idempotency_key.clone(),
    }
}

impl Store {
    /// Approves what most reviewers of a belief decided as a policy of another scope. The
    /// caller needs `Recall` for the belief and `Promote` in the target, and must be a
    /// person.
    ///
    /// # Errors
    /// Fails without storing anything when the request is invalid or denied, the belief
    /// does not exist or has no majority for the decision, a key is reused, or a verified
    /// fact of the target says otherwise.
    pub fn promote(
        &self, identity: &Identity, promotion: &Promotion, clock: impl FnOnce() -> Timestamp,
    ) -> Result<Promoted, StoreError> {
        let fingerprint = Fingerprint::of(promotion)?;
        let guard = self.begin()?;
        let now = clock();
        now.to_rfc3339().map_err(|_| StoreError::Inconsistent("the clock is out of range"))?;
        // First, so that others cannot use this to find out what exists.
        self.check_access(identity, &promotion.target, Action::Promote, || now)?;
        if !identity.principal().is_person() {
            return Err(StoreError::Denied);
        }
        let request = approval(promotion, now);
        request.validate()?;
        if let Some(promoted) = self.replay_promotion(identity, promotion, fingerprint)? {
            self.confirm_durable()?;
            return Ok(promoted);
        }
        let reviews = self.majority(identity, promotion, now)?;
        let promoted = self.write_promotion(identity, promotion, request, reviews, fingerprint)?;
        drop(guard);
        Ok(promoted)
    }

    fn replay_promotion(
        &self, identity: &Identity, promotion: &Promotion, fingerprint: Fingerprint,
    ) -> Result<Option<Promoted>, StoreError> {
        let Some(key) = &promotion.idempotency_key else { return Ok(None) };
        let tenant = identity.tenant();
        let receipt = self.get::<Receipt>(EVENTS, &receipt_key(tenant, &promotion.target, key))?;
        let Some(receipt) = receipt else { return Ok(None) };
        if receipt.actor != *identity.principal() {
            return Err(StoreError::KeyTaken);
        }
        if self.is_erased(tenant, receipt.event_id)? {
            return Err(StoreError::Erased);
        }
        if receipt.fingerprint != Some(fingerprint) {
            return Err(StoreError::PayloadMismatch { existing_event_id: receipt.event_id });
        }
        let support: Option<Support> = self.get(BELIEFS, &support_key(tenant, receipt.event_id))?;
        let promoted = support.ok_or(StoreError::Corrupt)?.promoted;
        Ok(Some(Promoted { replayed: true, ..promoted }))
    }

    /// The reviews that count for the decision, if they are a majority.
    fn majority(
        &self, identity: &Identity, promotion: &Promotion, now: Timestamp,
    ) -> Result<Vec<Uuid>, StoreError> {
        let belief = self.belief(identity, promotion.belief_id, || now)?;
        // The same answer whether it does not exist or may not be seen.
        let belief = belief.ok_or(StoreError::Denied)?;
        if belief.scope == promotion.target {
            return Err(InvalidInput::new("target", "must be another scope").into());
        }
        // Those that were not counted could turn the decision.
        let incomplete = belief.more || belief.unreadable;
        if incomplete || belief.decision() != Some(promotion.decision) {
            return Err(StoreError::NoMajority);
        }
        Ok(belief.sources(promotion.decision).collect())
    }

    /// The caller must hold the coordinator lock.
    fn write_promotion(
        &self, identity: &Identity, promotion: &Promotion, request: CaptureRequest,
        reviews: Vec<Uuid>, fingerprint: Fingerprint,
    ) -> Result<Promoted, StoreError> {
        let tenant = identity.tenant();
        let now = request.observed_at;
        let event_id = Uuid::now_v7();
        let fact = FactRequest {
            scope: promotion.target.clone(),
            claim: promotion.claim.clone(),
            change: Change::Record {
                value: promotion.value.clone(),
                valid: promotion.valid,
                verified: true,
                cardinality: promotion.cardinality,
            },
            sources: vec![event_id],
            reason: Some(promotion.reason.clone()),
            idempotency_key: None,
        };
        let mut batch = WriteBatch::default();
        let actor = identity.principal().clone();
        self.hide_erased_values(tenant, &fact)?;
        let last = self.advance(&mut batch, &sequence_key(tenant), 2)?;
        let recorded = self.add_fact(&mut batch, tenant, &fact, &actor, (last, now))?;
        let event = Event { event_id, sequence: last - 1, recorded_at: now, actor, request };
        let queued = self.add_event(&mut batch, tenant, &event, fingerprint)?;
        let promoted = Promoted {
            event_id,
            claim_id: recorded.claim_id,
            revision: recorded.revision,
            recorded_at: recorded.recorded_at,
            replayed: false,
        };
        for review in &reviews {
            let key = policies_of(tenant, *review).fixed(event_id.as_bytes()).into_bytes();
            self.put(&mut batch, BELIEFS, &key, &true)?;
        }
        let support = Support { belief_id: promotion.belief_id, reviews, promoted };
        self.put(&mut batch, BELIEFS, &support_key(tenant, event_id), &support)?;
        self.commit(batch)?;
        self.requeue([queued]);
        Ok(promoted)
    }

    /// The approvals of all policies for which no review is left once these events are
    /// erased, by scope. The caller must hold the coordinator lock.
    pub(crate) fn unsupported(
        &self, tenant: Uuid, erased: &BTreeSet<Uuid>,
    ) -> Result<BTreeMap<ScopePath, Vec<(Uuid, u64)>>, StoreError> {
        let mut policies = BTreeSet::new();
        for event_id in erased {
            for key in self.links(tenant, *event_id)? {
                policies.insert(Uuid::from_bytes(*key.last_chunk().ok_or(StoreError::Corrupt)?));
            }
        }
        let mut unsupported: BTreeMap<ScopePath, Vec<(Uuid, u64)>> = BTreeMap::new();
        for event_id in policies {
            // It may be erased already.
            let Some(location) = self.location(tenant, event_id)? else { continue };
            if !self.is_supported(tenant, event_id, erased)? {
                unsupported.entry(location.scope).or_default().push((event_id, location.sequence));
            }
        }
        Ok(unsupported)
    }

    fn is_supported(
        &self, tenant: Uuid, policy: Uuid, erased: &BTreeSet<Uuid>,
    ) -> Result<bool, StoreError> {
        let support = match self.get::<Support>(BELIEFS, &support_key(tenant, policy)) {
            Err(error) if error.is_damage() => None,
            support => support?,
        };
        let Some(support) = support else {
            // It is only known that one of its reviews goes. Better no policy than one
            // that nothing supports.
            tracing::error!(%policy, "what a policy rests on cannot be read, so it is erased");
            return Ok(false);
        };
        for review in support.reviews {
            if !erased.contains(&review) && !self.is_erased(tenant, review)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether one of these events approved a policy, or was a review behind one.
    pub(crate) fn had_support(
        &self, tenant: Uuid, event_ids: impl Iterator<Item = Uuid>,
    ) -> Result<bool, StoreError> {
        let family = self.family(BELIEFS)?;
        for event_id in event_ids {
            if self.db.get_pinned_cf(family, support_key(tenant, event_id))?.is_some()
                || !self.links(tenant, event_id)?.is_empty()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The keys that say which policies a review is behind.
    fn links(&self, tenant: Uuid, review: Uuid) -> Result<Vec<Box<[u8]>>, StoreError> {
        let prefix = policies_of(tenant, review).into_bytes();
        let start = IteratorMode::From(&prefix, Direction::Forward);
        let mut links = Vec::new();
        for entry in self.db.iterator_cf(self.family(BELIEFS)?, start) {
            let (key, _) = entry?;
            if !key.starts_with(&prefix) {
                break;
            }
            links.push(key);
        }
        Ok(links)
    }

    /// Drops what a policy rested on if this event approved it, and which policies it was
    /// behind if it was a review. That is only needed until it is erased.
    pub(crate) fn forget_support(
        &self, batch: &mut WriteBatch, tenant: Uuid, event_id: Uuid,
    ) -> Result<(), StoreError> {
        for link in self.links(tenant, event_id)? {
            self.delete(batch, BELIEFS, &link)?;
        }
        let key = support_key(tenant, event_id);
        let support = match self.get::<Support>(BELIEFS, &key) {
            // The links go with the reviews.
            Err(error) if error.is_damage() => None,
            support => support?,
        };
        for review in support.into_iter().flat_map(|support| support.reviews) {
            let link = policies_of(tenant, review).fixed(event_id.as_bytes()).into_bytes();
            self.delete(batch, BELIEFS, &link)?;
        }
        self.delete(batch, BELIEFS, &key)
    }
}

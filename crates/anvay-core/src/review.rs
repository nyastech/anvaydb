//! What a structured review says, and how reviews become votes. See
//! `docs/decisions/0011-learning-from-reviews.md`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::fact::check_names;
use crate::{CaptureRequest, Content, InvalidInput, Modality, Principal, ScopePath, Timestamp};

/// The field of an event's JSON content that holds the review.
const FIELD: &str = "review";
const MAX_ID_BYTES: usize = 256;
const MAX_REASON_BYTES: usize = 8 * 1024;

// Derived decoding of an enum also accepts a map such as `{"reject": null}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", try_from = "String")]
pub enum Decision {
    Approve,
    Reject,
}

impl TryFrom<String> for Decision {
    type Error = InvalidInput;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        match raw.as_str() {
            "approve" => Ok(Self::Approve),
            "reject" => Ok(Self::Reject),
            _ => Err(InvalidInput::new("decision", "must be approve or reject")),
        }
    }
}

/// What was judged, and in which campaigns this holds.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Topic {
    pub subject: String,
    pub campaign: BTreeMap<String, String>,
}

/// Letter case and repeated spaces make no difference.
fn plain(text: &str) -> String {
    text.split_whitespace().map(str::to_lowercase).collect::<Vec<_>>().join(" ")
}

impl Topic {
    /// # Errors
    /// Fails if a name is empty, too long or has control characters, or two names of
    /// the campaign are the same.
    pub fn new(subject: &str, campaign: &BTreeMap<String, String>) -> Result<Self, InvalidInput> {
        // Before spaces are joined, since a line break is one too.
        check_names(subject.trim(), None, campaign)?;
        let names = campaign.iter().map(|(name, value)| (plain(name), plain(value)));
        let topic = Self { subject: plain(subject), campaign: names.collect() };
        if topic.campaign.len() < campaign.len() {
            return Err(InvalidInput::new("campaign", "names the same thing twice"));
        }
        // Lower case can be longer.
        check_names(&topic.subject, None, &topic.campaign)?;
        Ok(topic)
    }

    /// The same for equal topics of one scope, and only for them. No claim has it.
    #[must_use]
    pub fn id(&self, scope: &ScopePath) -> Uuid {
        let mut hash = Sha256::new();
        let named = self.campaign.iter().flat_map(<[&String; 2]>::from);
        // A claim starts with its scope, which has a colon.
        for part in
            ["belief", scope.as_str(), &self.subject].into_iter().chain(named.map(String::as_str))
        {
            hash.update((part.len() as u64).to_be_bytes());
            hash.update(part);
        }
        let mut id = [0; 16];
        id.iter_mut().zip(hash.finalize()).for_each(|(to, from)| *to = from);
        uuid::Builder::from_custom_bytes(id).into_uuid()
    }

    /// Whether what was learned here holds in this campaign, given as a topic writes it.
    #[must_use]
    pub fn applies_to(&self, campaign: &BTreeMap<String, String>) -> bool {
        self.campaign.iter().all(|(name, value)| campaign.get(name) == Some(value))
    }
}

/// A review as its event has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Review {
    pub topic: Topic,
    pub decision: Decision,
    /// Who judged, which need not be who captured it.
    pub reviewer: Principal,
    /// A later review of the same reviewer with this ID replaces it.
    pub id: Option<String>,
    pub decided_at: Timestamp,
    pub reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    subject: String,
    decision: Decision,
    #[serde(default)]
    campaign: BTreeMap<String, String>,
    reviewer: Option<String>,
    id: Option<String>,
    decided_at: Option<String>,
    reason: Option<String>,
}

impl Review {
    /// The review in an event, or nothing if it has none.
    ///
    /// # Errors
    /// Fails if there is one that cannot count. The event is not worse for it.
    pub fn read(
        request: &CaptureRequest, captured_by: &Principal,
    ) -> Result<Option<Self>, InvalidInput> {
        let Content::Json { data } = &request.content else { return Ok(None) };
        let Some(review) = data.get(FIELD) else { return Ok(None) };
        if request.modality != Modality::Feedback {
            return Err(InvalidInput::new("modality", "must be feedback for a review to count"));
        }
        Self::parse(review, request.observed_at, captured_by).map(Some)
    }

    fn parse(
        review: &Value, observed_at: Timestamp, captured_by: &Principal,
    ) -> Result<Self, InvalidInput> {
        let form = "must be an object with a subject, a decision, and only the known fields";
        // An array of the fields in order could be decoded too.
        let raw = Some(review).filter(|review| review.is_object()).map(Raw::deserialize);
        let raw = raw.and_then(Result::ok).ok_or_else(|| InvalidInput::new("review", form))?;
        let topic = Topic::new(&raw.subject, &raw.campaign)?;
        let reviewer = match &raw.reviewer {
            Some(reviewer) => Principal::parse(reviewer)
                .map_err(|_| InvalidInput::new("reviewer", "must be an actor such as user:asha"))?,
            None if captured_by.is_person() => captured_by.clone(),
            None => {
                return Err(InvalidInput::new("reviewer", "is needed unless a user captures it"));
            }
        };
        let fits = |text: &Option<String>, most| {
            text.as_ref().is_none_or(|text| !text.trim().is_empty() && text.len() <= most)
        };
        if !fits(&raw.id, MAX_ID_BYTES) {
            return Err(InvalidInput::new("id", "must be 1 to 256 bytes"));
        }
        if !fits(&raw.reason, MAX_REASON_BYTES) {
            return Err(InvalidInput::new("reason", "must be 1 to 8192 bytes"));
        }
        let decided_at = raw.decided_at.as_deref().map_or(Ok(observed_at), |time| {
            Timestamp::parse_rfc3339(time)
                .map_err(|_| InvalidInput::new("decided_at", "must be an RFC 3339 time"))
        })?;
        // Such a mistake would keep out all that the reviewer decides later.
        if decided_at > observed_at {
            let reason = "must not be after the event was observed";
            return Err(InvalidInput::new("decided_at", reason));
        }
        let (decision, id, reason) = (raw.decision, raw.id, raw.reason);
        Ok(Self { topic, decision, reviewer, id, decided_at, reason })
    }
}

/// Orders beliefs. It is not a probability.
#[must_use]
pub fn score(support: u32, opposition: u32) -> f64 {
    let (support, opposition) = (f64::from(support), f64::from(opposition));
    (1.0 + support) / (2.0 + support + opposition)
}

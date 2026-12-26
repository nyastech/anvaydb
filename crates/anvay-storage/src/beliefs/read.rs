//! Which votes count, and what recall reads of beliefs.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use anvay_core::{Action, Decision, Principal, ScopePath, Timestamp, Topic};
use rocksdb::{Direction, IteratorMode, Snapshot};
use uuid::Uuid;

use super::{Cast, Head, Post, Rival, Space, head_key};
use crate::keys::{BELIEFS, Key, Kind};
use crate::records::decode;
use crate::{Identity, Store, StoreError};

/// Reviews of one belief that are read, and also of the threads that they are in.
const MAX_VOTES: usize = 1_000;
/// What one recall may read. It ends after the belief that goes beyond this. Of a single
/// belief, no more are read either, counting erased reviews that are not purged.
const MAX_READS: usize = 20_000;

/// One review of a belief.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vote {
    pub event_id: Uuid,
    pub decision: Decision,
    pub reviewer: Principal,
    pub captured_by: Principal,
    pub decided_at: Timestamp,
    /// False if a later decision of the reviewer took its place.
    pub counts: bool,
}

/// What the reviews of one topic say together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Belief {
    pub belief_id: Uuid,
    pub scope: ScopePath,
    pub topic: Topic,
    /// Newest first. A reviewer can have several, such as copies.
    pub votes: Vec<Vote>,
    /// There are older reviews that were not read.
    pub more: bool,
    /// A review could not be read.
    pub unreadable: bool,
}

impl Belief {
    /// The number of reviewers who decided like this.
    #[must_use]
    pub fn reviewers(&self, decision: Decision) -> u32 {
        let of = self.votes.iter().filter(|vote| vote.counts && vote.decision == decision);
        let different: BTreeSet<_> = of.map(|vote| &vote.reviewer).collect();
        u32::try_from(different.len()).unwrap_or(u32::MAX)
    }

    /// The events behind the votes for a decision.
    pub fn sources(&self, decision: Decision) -> impl Iterator<Item = Uuid> {
        let counts = move |vote: &&Vote| vote.counts && vote.decision == decision;
        self.votes.iter().filter(counts).map(|vote| vote.event_id)
    }

    /// The decision with more reviewers, if there is one.
    #[must_use]
    pub fn decision(&self) -> Option<Decision> {
        let (yes, no) = (self.reviewers(Decision::Approve), self.reviewers(Decision::Reject));
        match yes.cmp(&no) {
            Ordering::Greater => Some(Decision::Approve),
            Ordering::Less => Some(Decision::Reject),
            Ordering::Equal => None,
        }
    }
}

/// How a recall of beliefs went.
// Each says something different that a caller may have to know.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecalledBeliefs {
    /// False if a belief has gone since the index saw it.
    pub unchanged: bool,
    pub unreadable: bool,
    /// False if it ended before the last candidate.
    pub finished: bool,
    /// Beliefs that match were left out, since they hold in other campaigns.
    pub elsewhere: bool,
}

const COMPLETE: RecalledBeliefs =
    RecalledBeliefs { unchanged: true, unreadable: false, finished: true, elsewhere: false };

/// A belief as the index stores it.
#[derive(Debug, Clone)]
pub struct BeliefText {
    pub scope: ScopePath,
    pub sequence: u64,
    pub text: String,
}

/// The newest entries under a prefix that ends in an event ID.
struct Newest<T> {
    /// Each with the first change of its erasure, if it is erased.
    entries: Vec<(Uuid, T, Option<u64>)>,
    more: bool,
    unreadable: bool,
    /// Whether one that cannot be read is not erased.
    damaged_left: bool,
}

/// By belief, whether it is a rejection, and the erasure.
type Rivals = BTreeMap<(Uuid, bool, Option<u64>), Rival>;

/// Of those that would replace the same reviews, only the latest matters. There can be
/// very many, so they are not searched.
fn add_rival(rivals: &mut Rivals, rival: Rival) {
    let Post { belief_id, decision, when } = rival.post;
    let key = (belief_id, decision == Decision::Reject, rival.erased);
    let latest = rivals.entry(key).or_insert(rival);
    if latest.post.when < when {
        *latest = rival;
    }
}

type Threads = BTreeMap<Uuid, Rivals>;

/// What one answer looks at.
struct Look<'a> {
    view: &'a Snapshot<'a>,
    tenant: Uuid,
    /// Whether some events of the scope may be erased but not purged.
    erasing: bool,
}

impl Store {
    fn newest<T: serde::de::DeserializeOwned>(
        &self, look: &Look<'_>, prefix: Key,
    ) -> Result<Newest<T>, StoreError> {
        let last = prefix.clone().fixed(Uuid::max().as_bytes()).into_bytes();
        let prefix = prefix.into_bytes();
        let start = IteratorMode::From(&last, Direction::Reverse);
        let mut newest =
            Newest { entries: Vec::new(), more: false, unreadable: false, damaged_left: false };
        let mut left = 0;
        for (count, entry) in look.view.iterator_cf(self.family(BELIEFS)?, start).enumerate() {
            let (key, value) = entry?;
            let Some(id) = key.strip_prefix(prefix.as_slice()) else { break };
            let event_id = Uuid::from_slice(id).map_err(|_| StoreError::Corrupt)?;
            let erased =
                if look.erasing { self.erased_by(look.view, look.tenant, event_id)? } else { None };
            // Erased ones take no place of others, or a purge would change the answer.
            if count == MAX_READS || (erased.is_none() && left == MAX_VOTES) {
                newest.more = true;
                break;
            }
            left += usize::from(erased.is_none());
            // One damaged review must not hide the others.
            if let Ok(entry) = decode(&value) {
                newest.entries.push((event_id, entry, erased));
            } else {
                // An erased one may have replaced others, which the purge finds out.
                tracing::error!(%event_id, "a vote cannot be read, so it does not count");
                newest.unreadable = true;
                newest.damaged_left |= erased.is_none();
            }
        }
        Ok(newest)
    }

    /// Whether an entry under a prefix that ends in an event ID is not erased. The newest
    /// are known to be, so it begins with the oldest. It has no limit, since a wrong answer
    /// would either hide a review or tell the names of an erased one. Purges make it short.
    fn has_unerased(&self, look: &Look<'_>, prefix: Key) -> Result<bool, StoreError> {
        let prefix = prefix.into_bytes();
        let start = IteratorMode::From(&prefix, Direction::Forward);
        for entry in look.view.iterator_cf(self.family(BELIEFS)?, start) {
            let (key, _) = entry?;
            let Some(id) = key.strip_prefix(prefix.as_slice()) else { break };
            let event_id = Uuid::from_slice(id).map_err(|_| StoreError::Corrupt)?;
            if self.erased_by(look.view, look.tenant, event_id)?.is_none() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The reviews of each thread that these are in. Also returns whether some were left
    /// out, and whether some could not be read.
    fn threads(
        &self, look: &Look<'_>, space: Space<'_>, casts: &[(Uuid, Cast, Option<u64>)],
        reads: &mut usize,
    ) -> Result<(Threads, bool, bool), StoreError> {
        let mut threads = Threads::new();
        let (mut posts, mut more, mut unreadable) = (0, false, false);
        let left = casts.iter().filter(|(.., erased)| erased.is_none());
        for thread in left.filter_map(|(_, cast, _)| cast.thread) {
            if threads.contains_key(&thread) {
                continue;
            }
            if posts >= MAX_VOTES || *reads >= 2 * MAX_READS {
                more = true;
                break;
            }
            let found = self.newest::<Post>(look, space.posts(thread))?;
            // Erased ones take no place of others, or a purge would change the answer.
            posts += found.entries.iter().filter(|(.., erased)| erased.is_none()).count();
            *reads += found.entries.len();
            more |= found.more;
            unreadable |= found.unreadable;
            let rivals = threads.entry(thread).or_default();
            for (_, post, erased) in found.entries {
                add_rival(rivals, Rival { post, erased });
            }
        }
        Ok((threads, more, unreadable))
    }

    /// The belief with the votes that are left. Erased ones still replace others until
    /// they are purged, which then notes this at the others. So a purge changes no answer.
    fn read_belief(
        &self, view: &Snapshot<'_>, tenant: Uuid, belief_id: Uuid, head: Head, reads: &mut usize,
    ) -> Result<Option<Belief>, StoreError> {
        let Head { scope, topic, .. } = head;
        let space = Space { tenant, scope: &scope };
        let look = Look { view, tenant, erasing: self.is_erasing_at(view, tenant, &scope)? };
        let found = self.newest::<Cast>(&look, space.votes(belief_id))?;
        *reads += found.entries.len();
        let (threads, unread, damaged) = self.threads(&look, space, &found.entries, reads)?;
        let (more, unreadable) = (found.more || unread, found.unreadable || damaged);
        let mut own: BTreeMap<Principal, Rivals> = BTreeMap::new();
        let mut left = Vec::with_capacity(found.entries.len());
        for (event_id, cast, erased) in found.entries {
            let rival = Rival { post: cast.post(belief_id), erased };
            add_rival(own.entry(cast.reviewer.clone()).or_default(), rival);
            if erased.is_none() {
                left.push((event_id, cast));
            }
        }
        // Behind very many erased ones there can be others. If not, its names are erased too.
        if left.is_empty()
            && !found.damaged_left
            && !(found.more && self.has_unerased(&look, space.votes(belief_id))?)
        {
            return Ok(None);
        }
        let vote = |(event_id, cast): (Uuid, Cast)| {
            let post = cast.post(belief_id);
            let others = cast.thread.and_then(|thread| threads.get(&thread));
            let mut rivals =
                own.get(&cast.reviewer).into_iter().chain(others).flat_map(BTreeMap::values);
            // Without its thread, it is not known whether something replaced it.
            let known = cast.thread.is_none_or(|thread| threads.contains_key(&thread));
            let counts = known && !cast.replaced && !rivals.any(|rival| rival.replaces(&post));
            let Cast { decision, reviewer, captured_by, when, .. } = cast;
            let decided_at = when.decided_at;
            Vote { event_id, decision, reviewer, captured_by, decided_at, counts }
        };
        let votes = left.into_iter().map(vote).collect();
        let unreadable = unreadable || !self.are_votes_listed(tenant, &scope)?;
        Ok(Some(Belief { belief_id, scope, topic, votes, more, unreadable }))
    }

    /// One belief with its reviews. Returns `None` both when it does not exist and when
    /// the caller may not see it.
    ///
    /// # Errors
    /// Fails only when a record cannot be read.
    pub fn belief(
        &self, identity: &Identity, belief_id: Uuid, clock: impl FnOnce() -> Timestamp,
    ) -> Result<Option<Belief>, StoreError> {
        let view = self.snapshot();
        let tenant = identity.tenant();
        let head: Option<Head> = self.get_at(&view, BELIEFS, &head_key(tenant, belief_id))?;
        let Some(head) = head else { return Ok(None) };
        match self.check_access_at(&view, identity, &head.scope, Action::Recall, clock) {
            Err(StoreError::Denied) => Ok(None),
            allowed => {
                allowed?;
                self.read_belief(&view, tenant, belief_id, head, &mut 0)
            }
        }
    }

    /// Passes the beliefs of this scope that apply to the campaign to `each`, in order,
    /// until it returns `false`. A candidate is a belief ID with the number of the change
    /// that the index saw. The campaign must be as a [`Topic`] writes it.
    ///
    /// # Errors
    /// Returns [`StoreError::Denied`] unless the caller may recall the scope.
    pub fn recall_beliefs(
        &self, identity: &Identity, scope: &ScopePath,
        candidates: impl IntoIterator<Item = (Uuid, u64)>, campaign: &BTreeMap<String, String>,
        clock: impl FnOnce() -> Timestamp, mut each: impl FnMut(Belief) -> bool,
    ) -> Result<RecalledBeliefs, StoreError> {
        let view = self.snapshot();
        self.check_access_at(&view, identity, scope, Action::Recall, clock)?;
        let tenant = identity.tenant();
        let mut recalled = COMPLETE;
        recalled.unreadable = !self.are_votes_listed(tenant, scope)?;
        let mut reads = 0;
        for (belief_id, sequence) in candidates {
            if reads > MAX_READS {
                recalled.finished = false;
                break;
            }
            reads += 1;
            let head = match self.get_at::<Head>(&view, BELIEFS, &head_key(tenant, belief_id)) {
                Err(error) if error.is_damage() => {
                    recalled.unreadable = true;
                    continue;
                }
                head => head?,
            };
            let Some(head) = head.filter(|head| head.sequence == sequence) else {
                recalled.unchanged = false;
                continue;
            };
            // What the index says about scopes is not trusted.
            if head.scope != *scope {
                continue;
            }
            let applies = head.topic.applies_to(campaign);
            let Some(belief) = self.read_belief(&view, tenant, belief_id, head, &mut reads)? else {
                continue;
            };
            recalled.unreadable |= belief.unreadable;
            // One whose reviews are all erased says nothing, not even that it was there.
            recalled.elsewhere |= !applies;
            if applies && !each(belief) {
                recalled.finished = false;
                break;
            }
        }
        Ok(recalled)
    }

    /// Whether a change after `position` added or removed a belief of this scope.
    ///
    /// # Errors
    /// Fails if the record cannot be read.
    pub fn beliefs_changed_after(
        &self, tenant: Uuid, scope: &ScopePath, position: u64,
    ) -> Result<bool, StoreError> {
        let key = Space { tenant, scope }.under(Kind::NewestBeliefInScope).into_bytes();
        match self.get::<u64>(BELIEFS, &key) {
            Err(error) if error.is_damage() => Ok(true),
            newest => Ok(newest?.is_some_and(|newest| newest > position)),
        }
    }

    /// A belief as it is now, for the server's own indexing. It checks no access.
    ///
    /// # Errors
    /// Fails if the record cannot be read.
    pub fn belief_to_index(
        &self, tenant: Uuid, belief_id: Uuid,
    ) -> Result<Option<BeliefText>, StoreError> {
        let head: Option<Head> = self.get(BELIEFS, &head_key(tenant, belief_id))?;
        Ok(head.map(|Head { scope, topic, sequence }| {
            let names = topic.campaign.iter().flat_map(<[&String; 2]>::from);
            let words: Vec<_> = std::iter::once(&topic.subject).chain(names).cloned().collect();
            BeliefText { scope, sequence, text: words.join("\n") }
        }))
    }
}

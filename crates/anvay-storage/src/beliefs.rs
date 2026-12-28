//! Votes from reviews, and the beliefs that they form. See
//! `docs/decisions/0011-learning-from-reviews.md`.

mod listing;
mod portable;
mod promote;
mod purge;
mod read;

use anvay_core::{Decision, Principal, Review, ScopePath, Timestamp, Topic};
use rocksdb::WriteBatch;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub use self::promote::{Promoted, Promotion};
pub use self::read::{Belief, BeliefText, RecalledBeliefs, Vote};
use crate::keys::{BELIEFS, Key, Kind};
use crate::records::{Change, Event};
use crate::{Store, StoreError};

/// What one review adds to a belief.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Cast {
    decision: Decision,
    reviewer: Principal,
    captured_by: Principal,
    thread: Option<Uuid>,
    when: When,
    /// A later decision that is erased now had replaced it.
    replaced: bool,
}

/// Orders the reviews of one reviewer. The number of the event decides between equal times.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct When {
    decided_at: Timestamp,
    sequence: u64,
}

/// What decides which of two reviews counts.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct Post {
    belief_id: Uuid,
    decision: Decision,
    when: When,
}

/// A review that can replace others of the same reviewer.
#[derive(Debug, Clone, Copy)]
struct Rival {
    post: Post,
    /// The change that erased it. What was stored after that is not affected by it, or an
    /// answer would depend on when it is purged.
    erased: Option<u64>,
}

impl Rival {
    fn replaces(&self, other: &Post) -> bool {
        let Post { belief_id, decision, when } = self.post;
        // Copies of one review do not replace each other.
        let differs = (belief_id, decision) != (other.belief_id, other.decision);
        let was_there = self.erased.is_none_or(|erased| other.when.sequence < erased);
        differs && was_there && when > other.when
    }
}

impl Cast {
    fn new(event: &Event, review: &Review) -> Self {
        Self {
            decision: review.decision,
            reviewer: review.reviewer.clone(),
            captured_by: event.actor.clone(),
            thread: thread_of(review),
            when: When { decided_at: review.decided_at, sequence: event.sequence },
            replaced: false,
        }
    }

    const fn post(&self, belief_id: Uuid) -> Post {
        Post { belief_id, decision: self.decision, when: self.when }
    }
}

/// Where the vote of an event is.
#[derive(Serialize, Deserialize)]
struct Placed {
    belief_id: Uuid,
    thread: Option<Uuid>,
    /// Whom the vote counts for, if an import gave them another name than the event has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reviewer: Option<Principal>,
}

impl Placed {
    fn of(event: &Event, review: &Review) -> Self {
        let belief_id = review.topic.id(&event.request.scope);
        Self { belief_id, thread: thread_of(review), reviewer: None }
    }
}

/// The names of a belief, which exists while it has a vote.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Head {
    scope: ScopePath,
    topic: Topic,
    /// The change that added it.
    sequence: u64,
}

/// The tenant and scope that a call may touch.
#[derive(Clone, Copy)]
struct Space<'a> {
    tenant: Uuid,
    scope: &'a ScopePath,
}

impl Space<'_> {
    fn under(self, kind: Kind) -> Key {
        Key::tenant(kind, self.tenant).text(self.scope.as_str())
    }

    fn votes(self, belief_id: Uuid) -> Key {
        self.under(Kind::Vote).fixed(belief_id.as_bytes())
    }

    fn vote(self, belief_id: Uuid, event_id: Uuid) -> Vec<u8> {
        self.votes(belief_id).fixed(event_id.as_bytes()).into_bytes()
    }

    fn posts(self, thread: Uuid) -> Key {
        self.under(Kind::Thread).fixed(thread.as_bytes())
    }

    fn post(self, thread: Uuid, event_id: Uuid) -> Vec<u8> {
        self.posts(thread).fixed(event_id.as_bytes()).into_bytes()
    }
}

fn head_key(tenant: Uuid, belief_id: Uuid) -> Vec<u8> {
    Key::tenant(Kind::Belief, tenant).fixed(belief_id.as_bytes()).into_bytes()
}

fn placed_key(tenant: Uuid, event_id: Uuid) -> Vec<u8> {
    Key::tenant(Kind::EventVote, tenant).fixed(event_id.as_bytes()).into_bytes()
}

/// The thread that a review belongs to. Its name says nothing about the reviewer.
fn thread_of(review: &Review) -> Option<Uuid> {
    let id = review.id.as_ref()?;
    let mut hash = Sha256::new();
    for part in [review.reviewer.as_str(), id] {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part);
    }
    let mut thread = [0; 16];
    thread.iter_mut().zip(hash.finalize()).for_each(|(to, from)| *to = from);
    Some(uuid::Builder::from_custom_bytes(thread).into_uuid())
}

impl Store {
    /// Whether the belief of this review has to be added.
    pub(crate) fn is_new_belief(
        &self, tenant: Uuid, scope: &ScopePath, review: &Review,
    ) -> Result<bool, StoreError> {
        match self.get::<Head>(BELIEFS, &head_key(tenant, review.topic.id(scope))) {
            // Written again, so that damage there does not keep reviews from being stored.
            Err(error) if error.is_damage() => Ok(true),
            head => Ok(head?.is_none()),
        }
    }

    /// Adds the vote of an event, and the belief if a number for that change is given. The
    /// caller must hold the coordinator lock.
    pub(crate) fn add_vote(
        &self, batch: &mut WriteBatch, tenant: Uuid, event: &Event, review: &Review,
        replaced: bool, added: Option<u64>,
    ) -> Result<(), StoreError> {
        let event_id = event.event_id;
        let scope = &event.request.scope;
        let space = Space { tenant, scope };
        let belief_id = review.topic.id(scope);
        let cast = Cast { replaced, ..Cast::new(event, review) };
        let thread = cast.thread;
        self.put(batch, BELIEFS, &space.vote(belief_id, event_id), &cast)?;
        self.put(batch, BELIEFS, &placed_key(tenant, event_id), &Placed::of(event, review))?;
        if let Some(thread) = thread {
            let post = cast.post(belief_id);
            self.put(batch, BELIEFS, &space.post(thread, event_id), &post)?;
        }
        if let Some(sequence) = added {
            let head = Head { scope: scope.clone(), topic: review.topic.clone(), sequence };
            self.put(batch, BELIEFS, &head_key(tenant, belief_id), &head)?;
            self.log_belief(batch, space, belief_id, sequence)?;
        }
        Ok(())
    }

    /// Tells the index that a belief was added or is gone.
    fn log_belief(
        &self, batch: &mut WriteBatch, space: Space<'_>, belief_id: Uuid, sequence: u64,
    ) -> Result<(), StoreError> {
        let newest = space.under(Kind::NewestBeliefInScope).into_bytes();
        self.put(batch, BELIEFS, &newest, &sequence)?;
        self.log_change(batch, space.tenant, sequence, Change::Belief { belief_id })
    }
}

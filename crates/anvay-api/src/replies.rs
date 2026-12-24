//! Memory held by replies that clients have not read yet.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anvay_core::Principal;
use anvay_storage::Identity;
use bytes::Bytes;
use tokio::sync::Notify;
use tokio::time::timeout;
use uuid::Uuid;

use crate::error::ApiError;
use crate::limits::Limits;

/// How long a request waits for other replies to be read.
const PATIENCE: Duration = Duration::from_secs(5);

type Key = (Uuid, Principal);

/// Counts the memory of each caller's replies.
pub struct Replies {
    used: Mutex<HashMap<Key, usize>>,
    freed: Notify,
    total: usize,
    per_caller: usize,
}

/// Memory set aside for one reply. Dropping it frees the memory.
pub struct Reserved {
    replies: Arc<Replies>,
    key: Key,
    size: usize,
}

struct Reply {
    body: Vec<u8>,
    _reserved: Reserved,
}

impl AsRef<[u8]> for Reply {
    fn as_ref(&self) -> &[u8] {
        &self.body
    }
}

impl Replies {
    pub fn new(limits: Limits) -> Self {
        let (total, per_caller) = (limits.reply_bytes, limits.caller_reply_bytes);
        Self { used: Mutex::default(), freed: Notify::new(), total, per_caller }
    }

    fn try_reserve(self: &Arc<Self>, key: &Key, size: usize) -> Option<Reserved> {
        let mut used = self.used.lock().unwrap_or_else(PoisonError::into_inner);
        let all: usize = used.values().sum();
        let own = used.get(key).copied().unwrap_or(0);
        if all + size > self.total || own + size > self.per_caller {
            return None;
        }
        used.insert(key.clone(), own + size);
        drop(used);
        Some(Reserved { replies: Arc::clone(self), key: key.clone(), size })
    }

    /// Sets memory aside before a reply is built, so it must be the most that
    /// the reply can need.
    pub async fn reserve(
        self: &Arc<Self>, identity: &Identity, size: usize,
    ) -> Result<Reserved, ApiError> {
        let key = (identity.tenant(), identity.principal().clone());
        timeout(PATIENCE, async {
            loop {
                // Registered first, so nothing freed after the attempt is missed.
                let mut freed = std::pin::pin!(self.freed.notified());
                freed.as_mut().enable();
                if let Some(reserved) = self.try_reserve(&key, size) {
                    return reserved;
                }
                freed.await;
            }
        })
        .await
        .map_err(|_| ApiError::busy())
    }

    fn free(&self, key: &Key, size: usize) {
        let mut used = self.used.lock().unwrap_or_else(PoisonError::into_inner);
        if let Entry::Occupied(mut own) = used.entry(key.clone()) {
            *own.get_mut() -= size;
            if *own.get() == 0 {
                own.remove();
            }
        }
        drop(used);
        self.freed.notify_waiters();
    }
}

impl Reserved {
    /// Gives back what the finished reply does not need, and the rest once the
    /// reply is sent or its connection is closed.
    pub fn hold(mut self, mut body: Vec<u8>) -> Bytes {
        body.shrink_to_fit();
        debug_assert!(body.len() <= self.size, "a reply is larger than its reservation");
        let spare = self.size.saturating_sub(body.len());
        self.size -= spare;
        self.replies.free(&self.key, spare);
        Bytes::from_owner(Reply { body, _reserved: self })
    }
}

impl Drop for Reserved {
    fn drop(&mut self) {
        self.replies.free(&self.key, self.size);
    }
}

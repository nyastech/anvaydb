//! Lets job updates travel in a capture's write, so that they need no disk sync
//! of their own. A sync takes milliseconds and only one runs at a time, so each
//! one spent on jobs would be taken from captures.

use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{MutexGuard, PoisonError};
use std::time::Duration;

use anvay_core::{JobPolicy, Timestamp};
use rocksdb::WriteBatch;
use uuid::Uuid;

use crate::jobs::Prepared;
use crate::{Exchange, Finished, Store, StoreError};

/// Everything [`Store::exchange`] needs except the time.
#[derive(Debug, Clone)]
pub struct ExchangeRequest {
    pub worker: Uuid,
    pub finished: Vec<Finished>,
    pub claim: usize,
    pub policy: JobPolicy,
}

/// A request waiting for someone else's write.
pub struct Passenger {
    request: ExchangeRequest,
    reply: SyncSender<Result<Exchange, StoreError>>,
}

/// A request that is part of a write. If it is dropped before
/// [`Store::arrive`], the write failed and the sender learns that.
pub struct Aboard {
    prepared: Prepared,
    reply: SyncSender<Result<Exchange, StoreError>>,
}

const FAILED: StoreError = StoreError::Inconsistent("the shared write failed");

impl Store {
    fn passenger(&self) -> MutexGuard<'_, Option<Passenger>> {
        self.passenger.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Like [`Self::exchange`], but waits up to `patience` for a capture to carry
    /// the changes in its own write. The checks run at that moment, under the
    /// coordinator lock, so waiting makes none of them stale.
    ///
    /// # Errors
    /// Fails without a known outcome if the write is not durable.
    pub fn exchange_shared(
        &self, request: &ExchangeRequest, patience: Duration, clock: impl FnOnce() -> Timestamp,
    ) -> Result<Exchange, StoreError> {
        let answer = {
            let mut place = self.passenger();
            if place.is_some() {
                // Another worker is waiting already.
                drop(place);
                return self.exchange_now(request, clock);
            }
            let (reply, answer) = sync_channel(1);
            *place = Some(Passenger { request: request.clone(), reply });
            answer
        };
        match answer.recv_timeout(patience) {
            Ok(done) => done,
            Err(RecvTimeoutError::Disconnected) => Err(FAILED),
            Err(RecvTimeoutError::Timeout) => self.give_up(request, &answer, clock),
        }
    }

    /// Takes the request back and writes alone, unless a write has just taken it.
    fn give_up(
        &self, request: &ExchangeRequest, answer: &Receiver<Result<Exchange, StoreError>>,
        clock: impl FnOnce() -> Timestamp,
    ) -> Result<Exchange, StoreError> {
        // Only the worker that took the place can empty it like this: a place
        // that was taken and then filled again belongs to someone else.
        let mine = {
            let mut place = self.passenger();
            match answer.try_recv() {
                Ok(done) => return done,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => return Err(FAILED),
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
            let mine =
                place.as_ref().is_some_and(|waiting| waiting.request.worker == request.worker);
            if mine {
                *place = None;
            }
            mine
        };
        if mine { self.exchange_now(request, clock) } else { answer.recv().unwrap_or(Err(FAILED)) }
    }

    /// Starts a batch with the waiting request, if there is one. The caller must
    /// hold the coordinator lock, add its own changes, commit, and then call
    /// [`Self::arrive`]. A request that cannot be prepared fails alone.
    pub(crate) fn board(&self, now: Timestamp) -> (WriteBatch, Option<Aboard>) {
        let mut batch = WriteBatch::default();
        let Some(Passenger { request, reply }) = self.passenger().take() else {
            return (batch, None);
        };
        match self.prepare_exchange(&mut batch, &request, now) {
            Ok(prepared) => (batch, Some(Aboard { prepared, reply })),
            Err(error) => {
                // A send fails only if the worker is gone.
                let _ = reply.send(Err(error));
                (WriteBatch::default(), None)
            }
        }
    }

    /// Reports a committed request. The caller must still hold the lock.
    pub(crate) fn arrive(&self, aboard: Option<Aboard>) {
        if let Some(Aboard { prepared, reply }) = aboard {
            self.requeue(prepared.queue);
            let _ = reply.send(Ok(prepared.done));
        }
    }
}

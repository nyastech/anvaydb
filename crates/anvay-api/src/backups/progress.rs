//! How the backups of a running server are doing, and a way to ask it for a checkpoint. Commands
//! reach both through the socket in the data directory.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anvay_backup::Kept;
use anvay_core::Timestamp;
use anvay_storage::Store;
use anvay_worker::now;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::watch;
use uuid::Uuid;

/// What the log and the state say when a server may not serve yet.
pub const WAITS: &str = "this server waits until the place for the mark tells that no other copy of \
                         the store has taken over";

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum BackupCommand {
    /// Answers with a [`Request`] at once, since making one can take hours.
    BackUp,
    /// Whether the checkpoint for a request is there.
    Look(Request),
    State,
}

/// One that was asked for, by the server that it was asked of. Another one knows nothing of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    server: Uuid,
    number: u64,
}

/// How a request ended, if it has.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Asked {
    Waiting,
    Made { id: Uuid, bytes: u64 },
    Failed(String),
}

#[derive(Serialize)]
struct Failure {
    /// As text, since it is only shown.
    at: Value,
    why: String,
}

/// The last failure of each part, until it works again.
#[derive(Default)]
struct Failures {
    checkpoint: Option<Failure>,
    ledger: Option<Failure>,
    mark: Option<Failure>,
}

impl Failures {
    const fn of(&mut self, part: Part) -> &mut Option<Failure> {
        match part {
            Part::Checkpoint => &mut self.checkpoint,
            Part::Ledger => &mut self.ledger,
            Part::Mark => &mut self.mark,
        }
    }
}

/// What can fail apart from the others.
#[derive(Clone, Copy)]
pub enum Part {
    Checkpoint,
    Ledger,
    Mark,
}

#[derive(Default)]
struct Known {
    newest: Option<Timestamp>,
    /// Since when a checkpoint is being made, and the last request that it is for.
    under_way: Option<Timestamp>,
    taken: u64,
    /// The last requests that ended, each way.
    made: Option<(u64, Kept)>,
    failed: Option<(u64, String)>,
    failures: Failures,
    /// When it was last certain that no other copy of the store has taken over.
    confirmed: Option<Timestamp>,
    waits: bool,
}

struct Shared {
    server: Uuid,
    has_checkpoints: bool,
    asked: watch::Sender<u64>,
    known: Mutex<Known>,
}

#[derive(Clone)]
pub struct Progress(Arc<Shared>);

fn told(at: Option<Timestamp>) -> Value {
    at.and_then(|at| at.to_rfc3339().ok()).map_or(Value::Null, Value::from)
}

/// Whole seconds since then.
fn age(at: Timestamp) -> i64 {
    (now().as_micros() - at.as_micros()).max(0) / 1_000_000
}

impl Progress {
    pub fn new(has_checkpoints: bool) -> Self {
        Self(Arc::new(Shared {
            server: Uuid::now_v7(),
            has_checkpoints,
            asked: watch::Sender::new(0),
            known: Mutex::default(),
        }))
    }

    fn known(&self) -> MutexGuard<'_, Known> {
        // Each change is one step, so a panicked holder leaves nothing torn.
        self.0.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn newest(&self) -> Option<Timestamp> {
        self.known().newest
    }

    pub fn set_newest(&self, at: Option<Timestamp>) {
        self.known().newest = at;
    }

    pub fn set_waits(&self, waits: bool) {
        self.known().waits = waits;
    }

    pub fn waits(&self) -> bool {
        self.known().waits
    }

    pub fn works(&self, part: Part) {
        let mut known = self.known();
        if matches!(part, Part::Mark) {
            known.confirmed = Some(now());
        }
        *known.failures.of(part) = None;
    }

    pub fn fails(&self, part: Part, why: String) {
        *self.known().failures.of(part) = Some(Failure { at: told(Some(now())), why });
    }

    /// All requests until now are for what comes next. Later ones are for the one after it, since
    /// what they want in it may be too late for this one.
    pub fn take(&self) {
        let asked = *self.0.asked.borrow();
        self.known().taken = asked;
    }

    /// Ends once somebody waits for a checkpoint.
    pub async fn asked(&self) {
        let ended = self.known().ended();
        // The sender is in this object, so it is not gone.
        let _ = self.0.asked.subscribe().wait_for(|asked| *asked > ended).await;
    }

    pub fn begins(&self, at: Timestamp) {
        self.take();
        self.known().under_way = Some(at);
    }

    pub fn made(&self, at: Timestamp, kept: Kept) {
        self.works(Part::Checkpoint);
        let mut known = self.known();
        known.under_way = None;
        known.newest = Some(at);
        known.made = Some((known.taken, kept));
    }

    pub fn failed(&self, why: String) {
        self.fails(Part::Checkpoint, why.clone());
        let mut known = self.known();
        known.under_way = None;
        known.failed = Some((known.taken, why));
    }

    fn look(&self, Request { server, number }: Request) -> Result<Asked, String> {
        if server != self.0.server || number > *self.0.asked.borrow() {
            let again = "the server was started again meanwhile; ask for the checkpoint again";
            return Err(again.to_owned());
        }
        let known = self.known();
        // A later one has all that this one was to have.
        Ok(match (&known.made, &known.failed) {
            (Some((made, Kept { id, bytes })), _) if *made >= number => {
                Asked::Made { id: *id, bytes: *bytes }
            }
            (_, Some((failed, why))) if *failed >= number => Asked::Failed(why.clone()),
            _ => Asked::Waiting,
        })
    }

    fn back_up(&self) -> Result<Value, String> {
        if !self.0.has_checkpoints {
            return Err("this server makes no checkpoints; start it with --backup-url".to_owned());
        }
        if self.waits() {
            return Err(WAITS.to_owned());
        }
        let mut number = 0;
        self.0.asked.send_modify(|asked| {
            *asked += 1;
            number = *asked;
        });
        Ok(json!(Request { server: self.0.server, number }))
    }

    /// Blocks, since it reads what is pending from the store.
    fn state(&self, store: &Store) -> Value {
        let pending = store.pending_control().map_or(
            Value::Null,
            |pending| json!({ "changes": pending.changes, "since": told(pending.since) }),
        );
        let known = self.known();
        let failures = &known.failures;
        let state = json!({
            "waits_for_mark": known.waits,
            "makes_checkpoints": self.0.has_checkpoints,
            "newest_checkpoint": told(known.newest),
            "newest_checkpoint_age_seconds": known.newest.map(age),
            "checkpoint_under_way_since": told(known.under_way),
            "pending": pending,
            "last_confirmed": told(known.confirmed),
            "failures": {
                "checkpoint": failures.checkpoint, "ledger": failures.ledger, "mark": failures.mark,
            },
        });
        drop(known);
        state
    }

    pub fn run(&self, store: &Store, command: BackupCommand) -> Result<Value, String> {
        match command {
            BackupCommand::BackUp => self.back_up(),
            BackupCommand::Look(request) => Ok(json!(self.look(request)?)),
            BackupCommand::State => Ok(self.state(store)),
        }
    }
}

impl Known {
    /// The last request that is not waited for any more.
    fn ended(&self) -> u64 {
        let made = self.made.as_ref().map_or(0, |(number, _)| *number);
        made.max(self.failed.as_ref().map_or(0, |(number, _)| *number))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_request_is_only_ended_by_a_checkpoint_that_began_after_it() {
        let progress = Progress::new(true);
        let ask = || serde_json::from_value(progress.back_up().unwrap()).unwrap();
        let kept = Kept { id: Uuid::now_v7(), bytes: 7 };
        let made = Ok(Asked::Made { id: kept.id, bytes: 7 });
        let first = ask();
        progress.begins(now());
        let second = ask();
        progress.made(now(), kept);
        assert_eq!(progress.look(first), made);
        assert_eq!(progress.look(second), Ok(Asked::Waiting));
        // The next one is for all that wait.
        let third = ask();
        progress.begins(now());
        progress.failed("no room".to_owned());
        assert_eq!(progress.look(first), made);
        for request in [second, third] {
            assert_eq!(progress.look(request), Ok(Asked::Failed("no room".to_owned())));
        }
        // One that it makes by itself has what they wanted too.
        progress.begins(now());
        progress.made(now(), kept);
        assert_eq!(progress.look(third), made);
        assert!(Progress::new(true).look(first).unwrap_err().contains("started again"));
    }
}

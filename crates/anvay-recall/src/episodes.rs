//! The runs and conversations that the events found belong to.

use anvay_core::{ScopePath, Timestamp};
use anvay_storage::{Identity, is_episode};
use uuid::Uuid;

use crate::{Found, Question, Recall, RecallError};

/// Events of one episode whose texts are shown.
const EVENTS_SHOWN: usize = 8;
/// Events that one recall reads for all episodes together.
const MOST_READ: usize = 32;

/// Events that belong together, with how each begins in its own words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundEpisode {
    pub label: String,
    pub started_at: Timestamp,
    pub ended_at: Timestamp,
    pub count: usize,
    /// There are more events than were counted.
    pub more: bool,
    /// Those in the text, in its order.
    pub events: Vec<Uuid>,
    pub text: String,
}

impl Recall {
    /// Their texts take at most `budget` bytes together.
    pub(crate) fn episodes(
        &self, identity: &Identity, scope: &ScopePath, question: &Question<'_>, found: &[Found],
        budget: usize, clock: impl Fn() -> Timestamp,
    ) -> Result<Vec<FoundEpisode>, RecallError> {
        let mut labels: Vec<&String> = Vec::new();
        for label in found.iter().flat_map(|event| &event.labels) {
            if labels.len() < question.episodes && is_episode(label) && !labels.contains(&label) {
                labels.push(label);
            }
        }
        let mut episodes = Vec::with_capacity(labels.len());
        let share = budget / labels.len().max(1);
        let most = (MOST_READ / labels.len().max(1)).clamp(1, EVENTS_SHOWN);
        for label in labels {
            let Some(episode) = self.store.episode(identity, scope, label, most, &clock)? else {
                continue;
            };
            // One line break after each but the last.
            let each = (share / episode.events.len().max(1)).saturating_sub(1);
            let mut events = Vec::new();
            let mut texts = Vec::new();
            for event in episode.events {
                let mut text = event.request.content.readable();
                text.truncate(text.floor_char_boundary(each));
                if !text.is_empty() {
                    events.push(event.event_id);
                    texts.push(text);
                }
            }
            episodes.push(FoundEpisode {
                label: episode.label,
                started_at: episode.started_at,
                ended_at: episode.ended_at,
                count: episode.count,
                more: episode.more,
                events,
                text: texts.join("\n"),
            });
        }
        Ok(episodes)
    }
}

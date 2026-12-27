//! The options of `anvaydb serve` for suggested reviews.

use std::error::Error;
use std::time::Duration;

use anvay_embedding::{Suggester, SuggestionSettings};
use clap::Args;

use crate::embedding_options::key;

/// Read only from here, since other users of the machine can read a command line.
const KEY: &str = "ANVAY_SUGGESTION_KEY";

#[derive(Args)]
pub struct SuggestionOptions {
    /// On request, let a model at this address suggest structured reviews for a review in
    /// plain words. It must accept the common `POST /chat/completions` body. The text of
    /// each such event is sent there. The key comes only from `ANVAY_SUGGESTION_KEY`.
    // An address can contain a key, so the help text must not show it.
    #[arg(
        id = "suggestion-url",
        long = "suggestion-url",
        env = "ANVAY_SUGGESTION_URL",
        hide_env_values = true
    )]
    url: Option<String>,
    #[arg(id = "suggestion-model", long = "suggestion-model", env = "ANVAY_SUGGESTION_MODEL")]
    model: Option<String>,
    /// How long the model may take, in seconds. A request is closed after 60.
    #[arg(
        id = "suggestion-timeout",
        long = "suggestion-timeout",
        env = "ANVAY_SUGGESTION_TIMEOUT",
        default_value_t = 30,
        value_parser = clap::value_parser!(u64).range(1..=50)
    )]
    timeout: u64,
}

impl SuggestionOptions {
    /// The model, if one is configured. It is not contacted yet.
    pub fn suggester(self) -> Result<Option<Suggester>, Box<dyn Error>> {
        let (url, model) = match (self.url, self.model) {
            (None, None) => return Ok(None),
            (Some(url), Some(model)) => (url, model),
            _ => return Err("suggestions need an address and a model".into()),
        };
        let timeout = Duration::from_secs(self.timeout);
        let settings = SuggestionSettings { url, key: key(KEY)?, model, timeout };
        let suggester =
            Suggester::new(settings).map_err(|error| format!("suggestions: {error}"))?;
        Ok(Some(suggester))
    }
}

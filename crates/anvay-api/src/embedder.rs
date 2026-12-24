use std::sync::Arc;
use std::time::Duration;

use anvay_embedding::{Embeddings, Progress};
use tokio::sync::watch;
use tokio::time::sleep;

/// Waiting groups new events, so they need fewer calls.
const IDLE: Duration = Duration::from_millis(500);
/// Doubled for every further failure, so that a provider can recover.
const AFTER_FAILURE: Duration = Duration::from_secs(1);
const LONGEST: Duration = Duration::from_secs(60);

/// Sends new events to the provider until `stopped`. A step that is cut short
/// has stored nothing, or all of one batch.
pub async fn run(embeddings: Arc<Embeddings>, mut stopped: watch::Receiver<bool>) {
    let stop = async move {
        // An error means the sender is gone, which also means stop.
        let _ = stopped.wait_for(|stop| *stop).await;
    };
    let work = async {
        let mut after_failure = AFTER_FAILURE;
        loop {
            let wait = match embeddings.step().await {
                Ok(Progress::Behind) => Duration::ZERO,
                Ok(Progress::Idle | Progress::Applied) => IDLE,
                Err(error) => {
                    tracing::error!(%error, "events could not be embedded");
                    let wait = after_failure;
                    after_failure = (2 * after_failure).min(LONGEST);
                    sleep(wait).await;
                    continue;
                }
            };
            after_failure = AFTER_FAILURE;
            sleep(wait).await;
        }
    };
    tokio::select! {
        () = stop => {}
        () = work => {}
    }
}

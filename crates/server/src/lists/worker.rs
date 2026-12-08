//! Background retries for generated list structure and authoritative refills.

use std::time::Duration;

use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

use crate::AppState;

const EVERY: Duration = Duration::from_secs(5);

/// Starts list structure and refill work now and every five seconds afterward.
#[must_use]
pub fn spawn(state: AppState) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut every = tokio::time::interval(EVERY);
        every.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            every.tick().await;
            super::tables::retry_pending(&state).await;
        }
    })
}

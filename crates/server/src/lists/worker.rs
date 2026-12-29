//! Background retries for generated list structure and authoritative refills.

use std::time::Duration;
use std::{future::Future, sync::Arc};

use tokio::task::{JoinError, JoinHandle};
use tokio::time::MissedTickBehavior;

use crate::AppState;

const EVERY: Duration = Duration::from_secs(5);

/// Starts list structure and refill work now and every five seconds afterward.
#[must_use]
pub fn spawn(state: AppState) -> JoinHandle<()> {
    spawn_cycles(EVERY, move || {
        let state = state.clone();
        async move {
            super::tables::retry_pending(&state).await;
            super::migrate::run_cycle(&state).await;
            super::shown::run_cycle(&state).await;
        }
    })
}

fn spawn_cycles<C, F>(period: Duration, cycle: C) -> JoinHandle<()>
where
    C: Fn() -> F + Send + Sync + 'static,
    F: Future<Output = ()> + Send + 'static,
{
    let cycle = Arc::new(cycle);
    tokio::spawn(async move {
        let mut every = tokio::time::interval(period);
        every.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            every.tick().await;
            let mut running = AbortOnDrop::new(tokio::spawn(cycle()));
            if let Err(error) = running.join().await {
                log_cycle_failure(&error);
            }
        }
    })
}

fn log_cycle_failure(error: &JoinError) {
    eprintln!("sharecraft-server: list worker cycle failed: {error}");
}

/// A Tokio task owned by the scope that created it. Dropping the guard cancels the task.
pub(crate) struct AbortOnDrop(JoinHandle<()>);

impl AbortOnDrop {
    pub(crate) fn new(handle: JoinHandle<()>) -> Self {
        Self(handle)
    }

    /// Waits for the task to end.
    pub(crate) async fn join(&mut self) -> Result<(), JoinError> {
        (&mut self.0).await
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::panic)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::sync::{Notify, oneshot};

    use super::*;

    #[tokio::test]
    async fn a_panicking_cycle_does_not_stop_the_worker() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let continued = Arc::new(Notify::new());
        let worker = spawn_cycles(Duration::from_millis(1), {
            let attempts = Arc::clone(&attempts);
            let continued = Arc::clone(&continued);
            move || {
                let attempts = Arc::clone(&attempts);
                let continued = Arc::clone(&continued);
                async move {
                    if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                        panic!("injected list-worker cycle panic");
                    }
                    continued.notify_one();
                }
            }
        });
        let _worker = AbortOnDrop::new(worker);

        tokio::time::timeout(Duration::from_secs(1), continued.notified())
            .await
            .expect("the worker runs another cycle after a panic");
        assert!(attempts.load(Ordering::SeqCst) >= 2);
    }

    #[tokio::test]
    async fn dropping_the_worker_guard_aborts_the_task() {
        struct OnDrop(Option<oneshot::Sender<()>>);

        impl Drop for OnDrop {
            fn drop(&mut self) {
                if let Some(done) = self.0.take() {
                    let _ = done.send(());
                }
            }
        }

        let (done_tx, done_rx) = oneshot::channel();
        let guard = AbortOnDrop::new(tokio::spawn(async move {
            let _on_drop = OnDrop(Some(done_tx));
            std::future::pending::<()>().await;
        }));
        tokio::task::yield_now().await;
        drop(guard);

        tokio::time::timeout(Duration::from_secs(1), done_rx)
            .await
            .expect("the guarded task is cancelled")
            .expect("the cancellation drops the task future");
    }
}

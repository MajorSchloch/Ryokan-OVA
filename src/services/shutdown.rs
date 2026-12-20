//! Process-wide admission and draining for the single Ryokan server.
//! Axum owns open connections, but a disconnected browser can leave an
//! operation running. Keep that operation alive through its final writes.
use std::sync::LazyLock;

use tokio::signal::unix::{SignalKind, signal};
use tokio_util::{
    sync::CancellationToken,
    task::task_tracker::{TaskTracker, TaskTrackerToken},
};

static WORK: LazyLock<TaskTracker> = LazyLock::new(TaskTracker::new);
static STOP: LazyLock<CancellationToken> = LazyLock::new(CancellationToken::new);

/// Register synchronously before startup work. A signal received during
/// startup is remembered until the listener reaches graceful shutdown.
pub fn listen() -> std::io::Result<()> {
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    tokio::spawn(async move {
        let signal = tokio::select! {
            _ = term.recv() => "SIGTERM",
            _ = interrupt.recv() => "SIGINT",
        };
        WORK.close();
        STOP.cancel();
        tracing::info!(
            signal,
            active = WORK.len(),
            "Stopping Ryokan, draining active work"
        );
    });
    Ok(())
}

pub async fn requested() {
    STOP.cancelled().await;
}

pub fn stopping() -> bool {
    WORK.is_closed()
}

/// Hold this guard for one scheduled operation, including its bookkeeping.
/// Never hold it across the idle wait for the next run. Register first so
/// a concurrent close either observes the guard or rejects the new work.
pub fn admit() -> Option<TaskTrackerToken> {
    let guard = WORK.token();
    (!stopping()).then_some(guard)
}

/// Only for work owned by an admitted tick or an HTTP request. Children
/// may still be spawned during shutdown. Their parent or the open request
/// keeps the drain from completing before the child is registered.
pub fn spawn<F>(work: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    WORK.spawn(work)
}

/// Call only after Axum drained its connections. Docker's stop grace
/// period is the outer deadline. Never cancel a file move halfway through.
pub async fn drain() {
    WORK.wait().await;
}

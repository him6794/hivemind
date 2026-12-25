//! Ending the process when the system asks for it.
//!
//! `docker stop`, systemd and a closed terminal send SIGTERM or Ctrl+C. As the first process of a
//! container this one would otherwise ignore SIGTERM and be killed when the time given runs out.

use std::time::Duration;

/// Docker kills a container 10 seconds after asking it to stop; this ends before that.
const FORCE_AFTER: Duration = Duration::from_secs(9);
/// How long a leaving Worker finishes the tasks it has.
#[cfg(feature = "worker")]
const FINISH_TASKS_FOR: Duration = Duration::from_secs(6);
#[cfg(feature = "worker")]
const SAY_GOODBYE_FOR: Duration = Duration::from_secs(2);

/// Waits until the system asks this process to stop.
async fn stop_requested() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}

/// Turns the first request to stop into an orderly shutdown, also while the services still start.
/// A second request, or a shutdown that hangs, ends the process at once.
pub(crate) fn watch_for_stop() {
    tokio::spawn(async {
        if let Err(error) = stop_requested().await {
            tracing::warn!(%error, "requests to stop cannot be received");
            return;
        }
        tracing::info!("Shutdown requested");
        hivemind_client_runtime::request_shutdown();
        // A thread, because a runtime that is being dropped runs no more tasks.
        std::thread::spawn(|| {
            std::thread::sleep(FORCE_AFTER);
            std::process::exit(0);
        });
        let _ = stop_requested().await;
        std::process::exit(0);
    });
}

/// A Worker that leaves on purpose.
#[cfg(feature = "worker")]
pub(crate) struct LeavingWorker {
    pub executor: std::sync::Arc<hivemind_worker_executor::WorkerExecutor>,
    pub registration: std::sync::Arc<std::sync::Mutex<Option<tokio::sync::watch::Sender<bool>>>>,
}

#[cfg(feature = "worker")]
impl LeavingWorker {
    /// Tells Nodepool first, so no new task is sent here, then lets the running ones finish.
    pub(crate) async fn leave(self) {
        let registration = self
            .registration
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take();
        if let Some(registration) = registration {
            let _ = registration.send(true);
            let _ = tokio::time::timeout(SAY_GOODBYE_FOR, registration.closed()).await;
        }
        let running = self.executor.active_task_count();
        if running > 0 {
            tracing::info!(running, "finishing running tasks");
        }
        let _ = tokio::time::timeout(FINISH_TASKS_FOR, async {
            while self.executor.active_task_count() > 0 {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
    }
}

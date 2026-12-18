//! Keep installation checks off the inference path, including when an updater
//! replaces the bundle in place. Management operations share the same gate.
use super::{AdminState, Busy};
use crate::installation::{self, Installation};
use std::{
    path::Path,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant, SystemTime},
};

const INTERVAL: Duration = Duration::from_secs(10);
const RETRY: Duration = Duration::from_secs(60);

#[derive(Debug, PartialEq)]
struct Stamp {
    length: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    inode: u64,
}

fn stamp(path: &Path) -> Option<Stamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some(Stamp {
        length: meta.len(),
        modified: meta.modified().ok(),
        #[cfg(unix)]
        inode: std::os::unix::fs::MetadataExt::ino(&meta),
    })
}

fn files(install: &Installation) -> Vec<Option<Stamp>> {
    std::iter::once(&install.app_server_executable)
        .chain(&install.archive)
        .chain(&install.desktop_executable)
        .map(|path| stamp(path))
        .collect()
}

#[derive(Default)]
struct Monitor {
    observed: Option<(Installation, Vec<Option<Stamp>>)>,
    retry_at: Option<Instant>,
    #[cfg(windows)]
    checked: Option<Instant>,
}

impl Monitor {
    async fn poll(&mut self, state: &Arc<AdminState>, initial: bool) {
        let Ok(saved) = installation::read().await else {
            // First-use discovery and corrupt configuration recovery are explicit.
            self.observed = None;
            return;
        };
        let stamps = files(&saved);
        let unchanged = self
            .observed
            .as_ref()
            .is_some_and(|(old, previous)| old == &saved && previous == &stamps);
        let due = self.retry_at.is_some_and(|at| Instant::now() >= at);
        // The Microsoft Store can leave the old package intact at its own path.
        #[cfg(windows)]
        let due = due
            || (self.retry_at.is_none()
                && !saved.manually_configured
                && self
                    .checked
                    .is_some_and(|at| at.elapsed() >= Duration::from_secs(300)));
        if unchanged && !due {
            if self.retry_at.is_none() {
                state.profiles.drain_outdated(&saved).await;
            }
            return;
        }

        if state.busy.swap(true, Ordering::SeqCst) {
            return;
        }
        let busy = Busy(state.clone());
        // A user operation might have completed between the first read and
        // taking the gate. Never publish its predecessor over the new choice.
        if installation::read().await.as_ref().ok() != Some(&saved) {
            return;
        }
        let result = installation::check_saved(&state.native_runtime, &saved).await;
        let checked_at = crate::now_ms();
        let Ok(current) = installation::read().await else {
            return;
        };
        *state.installation_check.lock().unwrap() = Some((current.prepared_at.clone(), checked_at));
        if let Err(error) = result {
            self.observed = Some((saved, stamps));
            self.retry_at = Some(Instant::now() + RETRY);
            eprintln!("native_installation_check_failed: {}", error.code);
            return;
        }
        let changed = self
            .observed
            .as_ref()
            .is_none_or(|(old, _)| !old.same_runtime(&current))
            || !saved.same_runtime(&current)
            || self.retry_at.is_some();
        // If a file changed during verification, recheck on the next poll.
        let after = files(&current);
        self.observed = (saved.app_server_executable != current.app_server_executable
            || stamps == after)
            .then_some((current.clone(), after));
        self.retry_at = None;
        #[cfg(windows)]
        {
            self.checked = Some(Instant::now());
        }
        drop(busy);
        if changed {
            state
                .operations
                .invalidate_native_catalogs(&current.app_server_sha256);
            state.profiles.drain_outdated(&current).await;
            if !initial && !state.shutdown.is_cancelled() {
                super::super::activation::start_enabled(state);
            }
        }
    }
}

pub(in crate::admin) async fn watch(state: &Arc<AdminState>) {
    let mut monitor = Monitor::default();
    monitor.poll(state, true).await;
    let weak = Arc::downgrade(state);
    let shutdown = state.shutdown.clone();
    state.tasks.spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tokio::time::sleep(INTERVAL) => {}
            }
            let Some(state) = weak.upgrade() else { break };
            monitor.poll(&state, false).await;
        }
    });
}

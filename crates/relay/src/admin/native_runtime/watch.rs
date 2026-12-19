//! Keep installation checks off the inference path, including when an updater
//! replaces the bundle in place. Management operations share the same gate.
use super::{AdminState, Busy};
use crate::installation::{self, Installation};
use std::{
    path::Path,
    sync::{Arc, atomic::Ordering},
    time::{Duration, SystemTime},
};

const INTERVAL: Duration = Duration::from_secs(30 * 60);
const CLEANUP: Duration = Duration::from_secs(10);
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
    retrying: bool,
}

impl Monitor {
    async fn poll(&mut self, state: &Arc<AdminState>, initial: bool) -> Duration {
        let Ok(saved) = installation::read().await else {
            // First-use discovery and corrupt configuration recovery are explicit.
            self.observed = None;
            self.retrying = false;
            return INTERVAL;
        };
        let stamps = files(&saved);
        let unchanged = self
            .observed
            .as_ref()
            .is_some_and(|(old, previous)| old == &saved && previous == &stamps);
        // Windows Store updates may leave the old package intact at its own path.
        let check_package = cfg!(windows) && !saved.manually_configured;
        if unchanged
            && !self.retrying
            && !check_package
            && installation::validation_error(&saved).is_none()
        {
            return INTERVAL;
        }

        if state.busy.swap(true, Ordering::SeqCst) {
            return CLEANUP;
        }
        let busy = Busy(state.clone());
        // A user operation might have completed between the first read and
        // taking the gate. Never publish its predecessor over the new choice.
        if installation::read().await.as_ref().ok() != Some(&saved) {
            return CLEANUP;
        }
        let result = installation::check_saved(&state.native_runtime, &saved).await;
        let checked_at = crate::now_ms();
        let current = match result {
            Ok(current) => current,
            Err(error) => {
                *state.installation_check.lock().unwrap() =
                    Some((saved.prepared_at.clone(), checked_at));
                self.observed = Some((saved, stamps));
                self.retrying = true;
                eprintln!("native_installation_check_failed: {}", error.code);
                return RETRY;
            }
        };
        *state.installation_check.lock().unwrap() = Some((current.prepared_at.clone(), checked_at));
        let changed = self
            .observed
            .as_ref()
            .is_none_or(|(old, _)| !old.same_runtime(&current))
            || !saved.same_runtime(&current)
            || self.retrying;
        // If a file changed during verification, recheck on the next poll.
        let after = files(&current);
        self.observed = (saved.app_server_executable != current.app_server_executable
            || stamps == after)
            .then_some((current.clone(), after));
        self.retrying = false;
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
        if self.observed.is_some() {
            INTERVAL
        } else {
            CLEANUP
        }
    }

    async fn cleanup(&self, state: &AdminState) {
        let Some((observed, _)) = &self.observed else {
            return;
        };
        if self.retrying {
            state.profiles.drain_rejected(observed).await;
        } else {
            state.profiles.drain_outdated(observed).await;
        }
    }
}

pub(in crate::admin) async fn watch(state: &Arc<AdminState>) {
    let mut monitor = Monitor::default();
    let delay = monitor.poll(state, true).await;
    let weak = Arc::downgrade(state);
    let shutdown = state.shutdown.clone();
    state.tasks.spawn(async move {
        let mut cleanup = tokio::time::interval(CLEANUP);
        cleanup.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        cleanup.tick().await;
        let mut next = tokio::time::Instant::now() + delay;
        loop {
            let event = tokio::select! {
                _ = shutdown.cancelled() => break,
                event = wake(&mut cleanup, next, installation::wait_for_save()) => event,
            };
            let Some(state) = weak.upgrade() else { break };
            match event {
                Event::Cleanup => monitor.cleanup(&state).await,
                Event::Check => {
                    let delay = monitor.poll(&state, false).await;
                    next = tokio::time::Instant::now() + delay;
                }
            }
        }
    });
}

#[derive(Debug, PartialEq)]
enum Event {
    Check,
    Cleanup,
}

async fn wake(
    cleanup: &mut tokio::time::Interval,
    next: tokio::time::Instant,
    saved: impl Future<Output = ()>,
) -> Event {
    tokio::select! {
        biased;
        _ = saved => Event::Check,
        _ = tokio::time::sleep_until(next) => Event::Check,
        _ = cleanup.tick() => Event::Cleanup,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::{Instant, interval_at};

    #[tokio::test(start_paused = true)]
    async fn cleanup_does_not_trigger_or_postpone_checks() {
        for (delay, seconds) in [(INTERVAL, 1800), (RETRY, 60)] {
            let start = Instant::now();
            let mut cleanup = interval_at(start + CLEANUP, CLEANUP);
            for tick in 1..seconds / 10 {
                assert_eq!(
                    wake(&mut cleanup, start + delay, std::future::pending()).await,
                    Event::Cleanup
                );
                assert_eq!(start.elapsed(), Duration::from_secs(tick * 10));
            }
            assert_eq!(
                wake(&mut cleanup, start + delay, std::future::pending()).await,
                Event::Check
            );
            assert_eq!(start.elapsed(), Duration::from_secs(seconds));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn saved_installation_wakes_monitor_immediately() {
        let start = Instant::now();
        let mut cleanup = interval_at(start + CLEANUP, CLEANUP);
        let saved = tokio::sync::Notify::new();
        saved.notify_one();
        assert_eq!(
            wake(&mut cleanup, start + INTERVAL, saved.notified()).await,
            Event::Check
        );
        assert_eq!(start.elapsed(), Duration::ZERO);
    }
}

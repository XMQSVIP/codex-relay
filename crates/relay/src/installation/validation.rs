//! Only a successful check in this process can authorize reuse during an outage.
//! Keep the deadline monotonic and tied to the exact saved installation.
use super::{Error, Installation, Result};
use std::{sync::Mutex, time::Duration};
use tokio::time::Instant;

const GRACE: Duration = Duration::from_secs(30 * 60);
static STATUS: Mutex<Option<Status>> = Mutex::new(None);

struct Status {
    installation: Installation,
    failure: Option<Failure>,
}

struct Failure {
    error: Error,
    until: Option<Instant>,
    // Replacing this status after a monitor check closes all current receivers.
    pending: Option<tokio::sync::watch::Sender<()>>,
}

impl Status {
    fn verified(installation: &Installation) -> Self {
        Self {
            installation: installation.clone(),
            failure: None,
        }
    }

    fn failed(previous: Option<&Self>, installation: &Installation, error: &Error) -> Self {
        // Unknown errors, identity, path containment, signature and integrity
        // failures must not fall back to an existing host.
        let temporary = matches!(
            error.code.as_str(),
            "INSTALLATION_MISSING"
                | "DESKTOP_SELECTION"
                | "DESKTOP_BACKEND"
                | "MACOS_TIMEOUT"
                | "WINDOWS_DISCOVERY"
                | "PROCESS_TIMEOUT"
                | "VERSION_TIMEOUT"
        );
        let until = previous
            .filter(|s| temporary && s.installation == *installation)
            .and_then(|s| match &s.failure {
                None => Some(Instant::now() + GRACE),
                Some(failure) => failure.until,
            });
        Self {
            installation: installation.clone(),
            failure: Some(Failure {
                error: error.clone(),
                until,
                pending: None,
            }),
        }
    }
}

impl Failure {
    fn reusable(&self) -> bool {
        self.until.is_some_and(|until| Instant::now() < until)
    }
}

pub(super) fn record(saved: &Installation, result: &Result<Installation>) {
    let mut status = STATUS.lock().unwrap();
    *status = Some(match result {
        Ok(current) => Status::verified(current),
        Err(error) => Status::failed(status.as_ref(), saved, error),
    });
}

// Wake the monitor instead of launching discovery on every missing-file request.
pub(super) fn missing(saved: &Installation) -> bool {
    let mut status = STATUS.lock().unwrap();
    if status
        .as_ref()
        .is_some_and(|s| s.installation == *saved && s.failure.is_none())
    {
        *status = Some(Status::failed(status.as_ref(), saved, &missing_error()));
        super::cache::request_check();
    }
    status.as_ref().is_some_and(|s| s.installation == *saved)
}

impl Status {
    fn changed(&mut self, error: &Error) -> Option<tokio::sync::watch::Receiver<()>> {
        if let Some(failure) = &self.failure {
            return failure.pending.as_ref().map(|check| check.subscribe());
        }
        // A digest mismatch must force verification even with unchanged file
        // metadata. Never authorize new work using the mismatched executable.
        let (pending, checked) = tokio::sync::watch::channel(());
        self.failure = Some(Failure {
            error: error.clone(),
            until: None,
            pending: Some(pending),
        });
        super::cache::request_check();
        Some(checked)
    }
}

pub(super) async fn recheck_changed(saved: &Installation, error: Error) -> Result<()> {
    let pending = STATUS
        .lock()
        .unwrap()
        .as_mut()
        .filter(|s| s.installation == *saved)
        .and_then(|s| s.changed(&error));
    if let Some(mut pending) = pending {
        let _ = tokio::time::timeout(Duration::from_secs(20), pending.changed())
            .await
            .map_err(|_| error)?;
    }
    Ok(())
}

pub(super) fn missing_error() -> Error {
    Error::new(
        "INSTALLATION_MISSING",
        "Codex 安装文件暂时不可用，请检查安装路径。",
    )
}

fn failure<T>(installation: &Installation, f: impl FnOnce(&Failure) -> T) -> Option<T> {
    let status = STATUS.lock().unwrap();
    status
        .as_ref()
        .filter(|s| s.installation == *installation)?
        .failure
        .as_ref()
        .map(f)
}

pub(crate) fn validation_error(installation: &Installation) -> Option<Error> {
    failure(installation, |f| f.error.clone())
}

pub(crate) fn reuse_only(installation: &Installation) -> bool {
    failure(installation, Failure::reusable).unwrap_or(false)
}

/// Recheck after waiting for a slot. None means a new process would be needed.
pub(crate) fn check_worker(installation: &Installation, host: Option<&Installation>) -> Result<()> {
    failure(installation, |f| {
        if !f.reusable() {
            return Err(f.error.clone());
        }
        if host != Some(installation) {
            return Err(Error::new(
                "DESKTOP_INSTALLATION_STALE",
                "安装暂时不可用，当前没有可复用的匹配实例，请稍后重试。",
            ));
        }
        Ok(())
    })
    .unwrap_or(Ok(()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn digest_mismatch_blocks_reuse_and_waits_only_for_the_current_check() {
        let install = super::super::tests::cached_installation(std::path::Path::new("fixture"));
        let mut status = Status::verified(&install);
        let error = Error::new("CLI_VERSION", "changed");
        let mut first = status.changed(&error).unwrap();
        let mut second = status.changed(&error).unwrap();
        assert!(first.same_channel(&second));
        assert!(!status.failure.as_ref().unwrap().reusable());
        assert!(!first.has_changed().unwrap());
        // A rejected managed binary must release both waiters without
        // triggering another attempt for each subsequent inspection.
        status = Status::failed(Some(&status), &install, &error);
        assert!(first.changed().await.is_err());
        assert!(second.changed().await.is_err());
        assert!(status.changed(&error).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn only_verified_installations_get_one_window_and_security_errors_end_it() {
        let install = super::super::tests::cached_installation(std::path::Path::new("fixture"));
        let verified = Status::verified(&install);
        let temporary = Error::new("DESKTOP_SELECTION", "desktop restarting");
        let failed = |previous, error: &Error| Status::failed(previous, &install, error);
        let reusable = |s: &Status| s.failure.as_ref().unwrap().reusable();
        assert!(!reusable(&failed(None, &temporary)));
        let mut different = install.clone();
        different.prepared_at = 100.into();
        assert!(!reusable(&Status::failed(
            Some(&verified),
            &different,
            &temporary
        )));
        let first = failed(Some(&verified), &temporary);
        assert!(reusable(&first));
        for code in [
            "DESKTOP_SIGNATURE",
            "DESKTOP_IDENTITY",
            "DESKTOP_PATH",
            "CLI_VERSION",
            "ASAR_HEADER",
            "NATIVE_CLIENT_INFO",
            "UNKNOWN",
        ] {
            let blocked = Status::failed(Some(&first), &install, &Error::new(code, "unsafe"));
            assert!(!reusable(&blocked));
            assert!(!reusable(&Status::failed(
                Some(&blocked),
                &install,
                &temporary
            )));
        }
        tokio::time::advance(Duration::from_secs(1799)).await;
        let retry = Status::failed(Some(&first), &install, &missing_error());
        assert!(reusable(&retry));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(!reusable(&retry));
        assert!(!reusable(&Status::failed(
            Some(&retry),
            &install,
            &temporary
        )));
    }
}

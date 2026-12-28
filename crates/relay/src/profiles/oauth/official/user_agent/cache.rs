//! Only the desktop version and last check time are durable. Rebuild the UA with this binary's core.
use super::{FALLBACK, TIMEOUT, automatic, version_parts};
use reqwest::header::HeaderValue;
use serde::{Deserialize, Serialize};
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::sync::watch;

const DAY: Duration = Duration::from_secs(24 * 3600);

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Cache {
    version: String,
    checked_at_ms: u64,
}

impl Cache {
    pub(super) async fn load(path: &Path) -> Option<Self> {
        let path = path.to_owned();
        tokio::task::spawn_blocking(move || {
            let file = std::fs::File::open(path).ok()?;
            if !file.metadata().ok()?.is_file() {
                return None;
            }
            let mut bytes = Vec::new();
            file.take(4097).read_to_end(&mut bytes).ok()?;
            if bytes.len() > 4096 {
                return None;
            }
            let cache: Self = serde_json::from_slice(&bytes).ok()?;
            version_parts(&cache.version)?;
            Some(cache)
        })
        .await
        .ok()
        .flatten()
    }

    fn persist(&self, path: &Path) -> std::io::Result<()> {
        let parent = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
        std::fs::create_dir_all(parent)?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        file.write_all(&serde_json::to_vec(self)?)?;
        file.as_file().sync_all()?;
        file.persist(path).map_err(|err| err.error)?;
        Ok(())
    }

    pub(super) fn ua(&self) -> HeaderValue {
        automatic(&self.version)
    }

    fn remaining(&self, now: u64) -> Duration {
        // A clock rollback must not postpone the next check indefinitely.
        now.checked_sub(self.checked_at_ms)
            .map(|age| DAY.saturating_sub(Duration::from_millis(age)))
            .unwrap_or_default()
    }
}

pub(super) async fn run<F: Future<Output = Option<String>>>(
    path: PathBuf,
    cached: Option<Cache>,
    updates: watch::Sender<Option<HeaderValue>>,
    lookup: impl Fn() -> F,
) {
    let mut current = cached.unwrap_or_else(|| Cache {
        version: FALLBACK.into(),
        checked_at_ms: 0,
    });
    let initial = current.remaining(crate::now_ms());
    if !initial.is_zero() {
        tokio::time::sleep(initial).await;
    }
    loop {
        if let Ok(Some(version)) = tokio::time::timeout(TIMEOUT, lookup()).await
            && version_parts(&version).is_some()
        {
            current.version = version;
        }
        // Record failed attempts as well: a restart must not cause a retry storm.
        current.checked_at_ms = crate::now_ms();
        let next = tokio::time::Instant::now() + DAY;
        let snapshot = current.clone();
        let dest = path.clone();
        if !matches!(
            tokio::task::spawn_blocking(move || snapshot.persist(&dest)).await,
            Ok(Ok(()))
        ) {
            crate::service_log::event!(
                "official_transport: 无法保存 UA 版本缓存，将继续使用内存缓存。"
            );
        }
        updates.send_replace(Some(current.ua()));
        tokio::time::sleep_until(next).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::time::{Instant, advance};

    #[tokio::test(start_paused = true)]
    async fn idle_service_refreshes_daily_and_keeps_last_success_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/version.json");
        let (tx, mut rx) = watch::channel(None);
        let checks = Arc::new(AtomicUsize::new(0));
        let count = checks.clone();
        let task = tokio::spawn(run(path.clone(), None, tx, move || {
            let n = count.fetch_add(1, Ordering::SeqCst);
            async move {
                match n {
                    0 => Some("28.1.100".into()),
                    1 => None,
                    2 => Some("28.3.200".into()),
                    _ => panic!("unexpected update"),
                }
            }
        }));
        rx.changed().await.unwrap();
        assert_eq!(rx.borrow().as_ref().unwrap(), &automatic("28.1.100"));
        let start = Instant::now();
        advance(DAY - Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(checks.load(Ordering::SeqCst), 1);
        rx.changed().await.unwrap();
        assert_eq!(Instant::now() - start, DAY);
        assert_eq!(rx.borrow().as_ref().unwrap(), &automatic("28.1.100"));
        assert_eq!(Cache::load(&path).await.unwrap().version, "28.1.100");
        rx.changed().await.unwrap();
        assert_eq!(Instant::now() - start, DAY * 2);
        assert_eq!(rx.borrow().as_ref().unwrap(), &automatic("28.3.200"));
        task.abort();
        assert_eq!(Cache::load(&path).await.unwrap().version, "28.3.200");
    }

    #[tokio::test(start_paused = true)]
    async fn restart_uses_persisted_version_until_remaining_time_elapses() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ua.json");
        let age = Duration::from_secs(7 * 3600);
        let old = Cache {
            version: "28.4.5".into(),
            checked_at_ms: crate::now_ms() - age.as_millis() as u64,
        };
        old.persist(&path).unwrap();
        let cached = Cache::load(&path).await.unwrap();
        assert_eq!(cached.remaining(old.checked_at_ms - 1), Duration::ZERO);
        let (tx, mut rx) = watch::channel(Some(cached.ua()));
        let start = Instant::now();
        let task = tokio::spawn(run(path.clone(), Some(cached), tx, || async {
            Some("28.5.6".into())
        }));
        tokio::task::yield_now().await;
        assert_eq!(rx.borrow().as_ref().unwrap(), &automatic("28.4.5"));
        rx.changed().await.unwrap();
        let elapsed = Instant::now() - start;
        assert!(
            elapsed >= DAY - age - Duration::from_secs(30)
                && elapsed <= DAY - age + Duration::from_secs(1)
        );
        assert_eq!(rx.borrow().as_ref().unwrap(), &automatic("28.5.6"));
        task.abort();
        std::fs::write(&path, br#"{"version":"bad-version","checked_at_ms":123}"#).unwrap();
        assert!(Cache::load(&path).await.is_none());
    }
}

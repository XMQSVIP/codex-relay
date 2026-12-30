//! One writer per account generation. Readers can use the last success during refresh.
use super::{Config, unavailable};
use crate::error::Result;
use std::{
    collections::HashMap,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Mutex as AsyncMutex, OnceCell, OwnedMutexGuard},
    time::Instant,
};
use tokio_util::task::TaskTracker;
use uuid::Uuid;

const DAY_MS: u64 = 24 * 60 * 60 * 1000;
const MAX_AGE_MS: u64 = 7 * DAY_MS;
const MAX_FILE: u64 = 128 * 1024;
const CAPACITY: usize = 256;

#[derive(serde::Serialize, serde::Deserialize)]
struct Snapshot {
    scope: String,
    fetched_at_ms: u64,
    config: Config,
}

impl Snapshot {
    fn age(&self, now: u64) -> Option<u64> {
        // Never trust future timestamps after a clock rollback.
        now.checked_sub(self.fetched_at_ms)
            .filter(|age| *age < MAX_AGE_MS)
    }

    fn read(path: &Path, scope: &str) -> Option<Self> {
        if !path.symlink_metadata().ok()?.is_file() {
            return None;
        }
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .ok()?
            .take(MAX_FILE + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() as u64 > MAX_FILE {
            return None;
        }
        let mut saved: Self = serde_json::from_slice(&bytes).ok()?;
        if saved.scope != scope {
            return None;
        }
        saved.age(crate::now_ms())?;
        saved.config = Config::parse(serde_json::to_value(saved.config).ok()?).ok()?;
        Some(saved)
    }

    fn save(&self, path: &Path) -> std::io::Result<()> {
        // The account directory is owned by Profiles. Never recreate it after deletion.
        let directory = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
        if !directory.symlink_metadata()?.is_dir() {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        let mut temp = tempfile::NamedTempFile::new_in(directory)?;
        temp.write_all(&serde_json::to_vec(self)?)?;
        temp.as_file().sync_all()?;
        temp.persist(path).map_err(|e| e.error)?;
        Ok(())
    }
}

pub(super) struct Slot {
    scope: String,
    path: PathBuf,
    loaded: OnceCell<()>,
    saved: Mutex<Option<Arc<Snapshot>>>,
    retry_at: Arc<AsyncMutex<Option<Instant>>>,
    disk_writer: Arc<Mutex<()>>,
    retired: AtomicBool,
}

impl Slot {
    fn current(&self) -> Option<(Arc<Snapshot>, u64)> {
        let saved = self.saved.lock().unwrap().clone()?;
        let age = saved.age(crate::now_ms())?;
        Some((saved, age))
    }

    async fn load(self: &Arc<Self>) {
        // Readers arriving together on restart share just the disk read, so
        // none of them queue behind the eventual stale refresh.
        self.loaded
            .get_or_init(|| async {
                let slot = self.clone();
                let saved =
                    tokio::task::spawn_blocking(move || Snapshot::read(&slot.path, &slot.scope))
                        .await
                        .ok()
                        .flatten();
                *self.saved.lock().unwrap() = saved.map(Arc::new);
            })
            .await;
    }

    // Reading configuration may tolerate stale data. Authorizing inference
    // requires a fresh policy for this exact account generation.
    pub(super) async fn policy(
        self: Arc<Self>,
        fetch: impl Future<Output = Result<Config>>,
    ) -> Result<Config> {
        self.load().await;
        let writer = self.retry_at.clone().lock_owned().await;
        if self.retired.load(Ordering::Acquire) {
            return Err(unavailable());
        }
        if let Some((saved, age)) = self.current()
            && age < DAY_MS
        {
            return Ok(saved.config.clone());
        }
        if writer.is_some_and(|t| t > Instant::now()) {
            return Err(unavailable());
        }
        self.refresh(writer, fetch).await
    }

    // Before a native worker starts there is no identity for a refresh. Do not
    // put the first authenticated lookup into backoff on a cold cache miss.
    pub(super) async fn cached(self: Arc<Self>) -> Result<Config> {
        self.load().await;
        self.current()
            .map(|(saved, _)| saved.config.clone())
            .ok_or_else(unavailable)
    }

    pub(super) async fn get(
        self: Arc<Self>,
        tasks: &TaskTracker,
        fetch: impl Future<Output = Result<Config>> + Send + 'static,
    ) -> Result<Config> {
        self.load().await;
        // A cold reader waits for a concurrent fill. A stale reader never waits
        // for network I/O, even if another request has just started refreshing.
        let writer = match self.retry_at.clone().try_lock_owned() {
            Ok(guard) => guard,
            Err(_) => {
                if let Some((saved, _)) = self.current() {
                    return Ok(saved.config.clone());
                }
                self.retry_at.clone().lock_owned().await
            }
        };
        let backoff = writer.is_some_and(|t| t > Instant::now());
        if let Some((saved, age)) = self.current() {
            if age >= DAY_MS && !backoff {
                tasks.spawn(async move {
                    let _ = self.refresh(writer, fetch).await;
                });
            }
            return Ok(saved.config.clone());
        }
        if backoff {
            return Err(unavailable());
        }
        self.refresh(writer, fetch).await
    }

    async fn refresh(
        self: Arc<Self>,
        mut writer: OwnedMutexGuard<Option<Instant>>,
        fetch: impl Future<Output = Result<Config>>,
    ) -> Result<Config> {
        let Ok(config) = fetch.await else {
            // Retry more gently when a usable snapshot is available. Never
            // extend its lifetime on failures, including immediately before day 7.
            let delay = self
                .current()
                .map_or(15_000, |(_, age)| (15 * 60 * 1000).min(MAX_AGE_MS - age));
            *writer = Some(Instant::now() + Duration::from_millis(delay));
            return Err(unavailable());
        };
        *writer = None;
        let saved = Arc::new(Snapshot {
            scope: self.scope.clone(),
            fetched_at_ms: crate::now_ms(),
            config: config.clone(),
        });
        *self.saved.lock().unwrap() = Some(saved.clone());
        // Different bindings share a file. A late write from a retired binding
        // must never replace a newer login's snapshot, even after cancellation.
        let write = tokio::task::spawn_blocking(move || {
            let _lock = self.disk_writer.lock().unwrap();
            if self.retired.load(Ordering::Acquire) {
                return Ok(());
            }
            saved.save(&self.path)
        });
        if !matches!(write.await, Ok(Ok(()))) {
            crate::service_log::event!("predictions: 无法写入预测配置缓存，继续使用内存缓存。");
        }
        Ok(config)
    }
}

#[derive(Default)]
pub(in crate::profiles) struct Cache(Mutex<HashMap<Uuid, Arc<Slot>>>);
impl Cache {
    pub(super) fn slot(&self, root: &Path, id: Uuid, scope: String) -> Result<Arc<Slot>> {
        let mut slots = self.0.lock().unwrap();
        if let Some(slot) = slots.get(&id).filter(|slot| slot.scope == scope) {
            return Ok(slot.clone());
        }
        if slots.len() >= CAPACITY && !slots.contains_key(&id) {
            let old = slots
                .iter()
                .find(|(_, s)| Arc::strong_count(s) == 1 && Arc::strong_count(&s.disk_writer) == 1)
                .map(|(id, _)| *id)
                .ok_or_else(unavailable)?;
            slots.remove(&old);
        }
        let disk_writer = slots
            .get(&id)
            .map(|old| {
                old.retired.store(true, Ordering::Release);
                old.disk_writer.clone()
            })
            .unwrap_or_default();
        let slot = Arc::new(Slot {
            scope,
            path: root.join(id.to_string()).join("prediction-config.json"),
            loaded: Default::default(),
            saved: Default::default(),
            retry_at: Default::default(),
            disk_writer,
            retired: AtomicBool::new(false),
        });
        slots.insert(id, slot.clone());
        Ok(slot)
    }
}

#[cfg(test)]
mod tests;

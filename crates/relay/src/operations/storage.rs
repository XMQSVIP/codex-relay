//! Current database initialization and interrupted-request recovery.

use super::{AccountPolicy, Inner, Operations, Settings, runtime, schema};
use crate::error::{Error, Result};
use rusqlite::Connection;
use std::{
    collections::{HashMap, VecDeque},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::Notify;

pub(super) const BUSY_TIMEOUT: Duration = Duration::from_millis(500);

pub(super) struct DirectoryLock(pub(super) std::fs::File);

impl Drop for DirectoryLock {
    fn drop(&mut self) {
        // Release explicitly: a concurrently spawned child may temporarily hold
        // an inherited descriptor until exec closes it on Unix.
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

pub(super) fn storage(_: rusqlite::Error) -> Error {
    Error::new("OPERATIONS_STORAGE", "运行数据读写失败。")
}

impl Inner {
    // Hot journal writes use fixed statements on the same locked connection.
    // Only SQLite bytecode is reused. Bindings and execution are per request.
    pub(super) fn write_request(
        &self,
        sql: &'static str,
        params: impl rusqlite::Params,
    ) -> rusqlite::Result<usize> {
        self.db.prepare_cached(sql)?.execute(params)
    }
}

// Each cache belongs to one read-only connection. SQLite changes data_version
// when another connection commits, including deletes and out-of-process writes.
// Read the version while holding the reader, before executing the query.
#[derive(Default)]
pub(super) struct QueryCache {
    version: i64,
    entries: VecDeque<(String, serde_json::Value)>,
}
impl QueryCache {
    pub(super) fn get(&mut self, db: &Connection, key: &str) -> Result<Option<serde_json::Value>> {
        let version = db
            .pragma_query_value(None, "data_version", |row| row.get(0))
            .map_err(storage)?;
        if self.version != version {
            self.entries.clear();
            self.version = version;
        }
        Ok(self
            .entries
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, value)| value.clone()))
    }
    pub(super) fn put(&mut self, key: String, value: &serde_json::Value) {
        if key.len() > 4096
            || serde_json::to_vec(value).map_or(true, |bytes| bytes.len() > 512 * 1024)
        {
            return;
        }
        if self.entries.len() == 8 {
            self.entries.pop_front();
        }
        self.entries.push_back((key, value.clone()));
    }
}

impl Operations {
    pub(crate) async fn run_history_query<T: Send + 'static>(
        self: &Arc<Self>,
        query: impl FnOnce(&Self) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        // Queue on the async side instead of occupying blocking threads with a mutex wait.
        let permit = self
            .history_queries
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| Error::new("OPERATIONS_STORAGE", "统计读取已停止。"))?;
        let ops = self.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            query(&ops)
        })
        .await
        .map_err(|_| Error::new("OPERATIONS_STORAGE", "统计读取任务失败。"))?
    }

    pub fn open(root: &Path) -> Result<Arc<Self>> {
        std::fs::create_dir_all(root)?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(root.join("operations.lock"))?;
        fs2::FileExt::try_lock_exclusive(&lock)
            .map_err(|_| Error::new("OPERATIONS_LOCKED", "已有管理服务使用这份运行数据。"))?;
        let lock = DirectoryLock(lock);
        let db = Connection::open(root.join("operations.sqlite3")).map_err(storage)?;
        db.busy_timeout(BUSY_TIMEOUT).map_err(storage)?;
        schema::initialize(&db)?;
        let document: String = db
            .query_row("SELECT document FROM settings WHERE id=1", [], |r| r.get(0))
            .map_err(storage)?;
        let settings: Settings = serde_json::from_str(&document)?;
        if settings
            .accounts
            .iter()
            .any(|account| !AccountPolicy::valid_concurrency(account.max_concurrency))
        {
            return Err(Error::new(
                "INVALID_INPUT",
                "保存的账户并发上限必须为 1–30。",
            ));
        }
        schema::initialize_debug_storage(&db)?;
        schema::initialize_history_view(&db)?;
        db.execute("UPDATE requests SET request_content=NULL,response_content=NULL WHERE json_extract(request_content,'$.debug')=1 OR json_extract(response_content,'$.debug')=1", []).map_err(storage)?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")
            .map_err(storage)?;
        let runtime = runtime::load(&db)?;
        // A previous process cannot still own leases because the data-directory lock is held.
        db.execute("UPDATE requests SET status='interrupted', finished_at=?1,error_code='SERVICE_RESTARTED' WHERE status IN ('running','queued')",[crate::now_ms() as i64]).map_err(storage)?;
        super::retention::prune(&db, settings.retention_days)?;
        // WAL snapshots let history queries run without holding the admission lock.
        let reader = || {
            let db = Connection::open_with_flags(
                root.join("operations.sqlite3"),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .map_err(storage)?;
            db.busy_timeout(BUSY_TIMEOUT).map_err(storage)?;
            schema::initialize_history_view(&db)?;
            Ok::<_, Error>(Mutex::new(db))
        };
        let changed = Arc::new(Notify::new());
        Ok(Arc::new(Self {
            locations: crate::account_location::Manager::open(root)?,
            inner: Mutex::new(Inner {
                debug_epoch: 0,
                debug_enabled: false,
                runtime,
                proxy_changes: HashMap::new(),
                db,
                settings,
                active: HashMap::new(),
                cursor: HashMap::new(),
                storage_healthy: true,
                pending: VecDeque::new(),
                changed: changed.clone(),
                route_changes: tokio::sync::broadcast::channel(32).0,
                draining: false,
                direct_during_switch: None,
            }),
            history_cleanup: Mutex::new(()),
            history_db: reader()?,
            history_cache: Default::default(),
            usage_cache: Default::default(),
            quota_db: reader()?,
            key_db: reader()?,
            history_queries: Arc::new(tokio::sync::Semaphore::new(1)),
            changed,
            idle: Notify::new(),
            _lock: lock,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn directory_lock_releases_even_when_a_duplicate_descriptor_survives() {
        let dir = tempfile::tempdir().unwrap();
        let ops = Operations::open(dir.path()).unwrap();
        let duplicate = ops._lock.0.try_clone().unwrap();
        assert!(matches!(Operations::open(dir.path()), Err(e) if e.code == "OPERATIONS_LOCKED"));
        drop(ops);
        let reopened = Operations::open(dir.path()).unwrap();
        drop(duplicate);
        assert!(matches!(Operations::open(dir.path()), Err(e) if e.code == "OPERATIONS_LOCKED"));
        drop(reopened);
        assert!(Operations::open(dir.path()).is_ok());
    }

    #[test]
    fn statistics_and_account_metrics_do_not_take_the_admission_lock() {
        let dir = tempfile::tempdir().unwrap();
        let ops = Operations::open(dir.path()).unwrap();
        let guard = ops.inner.lock().unwrap();
        let reader = ops.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let result = reader.statistics(Default::default()).and_then(|_| {
                reader.account_metrics(crate::operations::AccountMetricsQuery {
                    from: 0,
                    to: crate::now_ms() as i64,
                    account_id: None,
                })
            });
            tx.send(result).unwrap();
        });
        let result = rx.recv_timeout(Duration::from_secs(5));
        drop(guard);
        thread.join().unwrap();
        result
            .expect("history queries waited for the admission lock")
            .unwrap();
    }

    #[test]
    fn a_history_snapshot_does_not_block_admission_or_settlement() {
        let dir = tempfile::tempdir().unwrap();
        let ops = Operations::open(dir.path()).unwrap();
        let reader = ops.history_db.lock().unwrap();
        let tx = reader.unchecked_transaction().unwrap();
        let count = |db: &Connection| {
            db.query_row::<i64, _, _>("SELECT COUNT(*) FROM requests", [], |row| row.get(0))
                .unwrap()
        };
        assert_eq!(count(&tx), 0);
        ops.begin(None, None, "diagnostic", "concurrent-write", false)
            .unwrap()
            .complete(Ok(()))
            .unwrap();
        assert_eq!(count(&tx), 0, "read snapshot changed during a query");
        tx.commit().unwrap();
        assert_eq!(count(&reader), 1);
        assert!(
            reader.execute("DELETE FROM requests", []).is_err(),
            "history connection must be read-only"
        );
    }
}

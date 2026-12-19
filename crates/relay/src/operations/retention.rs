//! Request retention shares the admission lock and never removes active work.

use super::{Operations, storage};
use crate::error::{Error, Result};
use rusqlite::Connection;

const BATCH_SIZE: usize = 1000;

pub(super) fn prune(db: &Connection, days: u32) -> Result<usize> {
    let cutoff = crate::now_ms().saturating_sub(u64::from(days) * 86_400_000) as i64;
    db.execute(
        "DELETE FROM requests WHERE id IN (SELECT id FROM requests WHERE started_at < ?1 AND status NOT IN ('running','queued') ORDER BY started_at LIMIT ?2)",
        rusqlite::params![cutoff, BATCH_SIZE as i64],
    ).map_err(storage)
}

fn prune_all(db: &Connection, days: u32) -> Result<usize> {
    let cutoff = crate::now_ms().saturating_sub(u64::from(days) * 86_400_000) as i64;
    // When virtually the entire journal expires, SQLite can clear its
    // b-trees in bulk. Only use this for a bounded set of small survivors
    // and no running/queued work or triggers. Keep original rowids and the
    // same transaction as the settings write, including rollback on error.
    let large: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM requests WHERE started_at<?1 LIMIT 1 OFFSET 4095)
        AND NOT EXISTS(SELECT 1 FROM requests WHERE started_at>=?1 LIMIT 1 OFFSET 256)
        AND NOT EXISTS(SELECT 1 FROM sqlite_master WHERE type='trigger' AND tbl_name='requests')",
            [cutoff],
            |r| r.get(0),
        )
        .map_err(storage)?;
    if large {
        let safe:bool=db.query_row("SELECT NOT EXISTS(SELECT 1 FROM requests WHERE status IN ('running','queued'))
          AND NOT EXISTS(SELECT 1 FROM requests WHERE started_at>=?1 AND (request_content IS NOT NULL OR response_content IS NOT NULL))",
            [cutoff],|r|r.get(0)).map_err(storage)?;
        if safe {
            let mut statement = db
                .prepare("SELECT rowid,* FROM requests WHERE started_at>=?1")
                .map_err(storage)?;
            let columns = statement.column_count();
            let rows = statement
                .query_map([cutoff], |row| {
                    (0..columns)
                        .map(|i| row.get::<_, rusqlite::types::Value>(i))
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .map_err(storage)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(storage)?;
            drop(statement);
            let deleted = db.execute("DELETE FROM requests", []).map_err(storage)?;
            if !rows.is_empty() {
                let names = db
                    .prepare("SELECT * FROM requests")
                    .map_err(storage)?
                    .column_names()
                    .iter()
                    .map(|name| format!("\"{}\"", name.replace('"', "\"\"")))
                    .collect::<Vec<_>>()
                    .join(",");
                let values = vec!["?"; columns].join(",");
                let mut insert = db
                    .prepare(&format!(
                        "INSERT INTO requests(rowid,{names}) VALUES({values})"
                    ))
                    .map_err(storage)?;
                for row in &rows {
                    insert
                        .execute(rusqlite::params_from_iter(row))
                        .map_err(storage)?;
                }
            }
            return Ok(deleted - rows.len());
        }
    }
    db.execute(
        "DELETE FROM requests WHERE started_at < ?1 AND status NOT IN ('running','queued')",
        [cutoff],
    )
    .map_err(storage)
}

impl Operations {
    pub(crate) async fn maintain_request_history(
        self: std::sync::Arc<Self>,
        shutdown: tokio_util::sync::CancellationToken,
    ) {
        let mut delay = std::time::Duration::from_secs(1);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tokio::time::sleep(delay) => {},
            }
            let ops = self.clone();
            // Await the in-flight batch on shutdown; do not detach database work.
            let result = tokio::task::spawn_blocking(move || ops.maintenance_batch()).await;
            delay = if matches!(result, Ok(Ok(true))) {
                std::time::Duration::from_millis(100)
            } else {
                std::time::Duration::from_secs(60)
            };
        }
    }

    // Never queue housekeeping behind a foreground operation while
    // holding the admission lock. Retry a busy writer on the next short
    // tick. All actual writes stay inside the normal consistency boundary.
    pub(super) fn maintenance_batch(&self) -> Result<bool> {
        use rusqlite::{ErrorCode, Transaction, TransactionBehavior};
        let mut inner = match self.inner.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::WouldBlock) => return Ok(true),
            Err(std::sync::TryLockError::Poisoned(e)) => panic!("{e}"),
        };
        let result = (|| {
            let db = &inner.db;
            db.busy_timeout(std::time::Duration::ZERO)
                .map_err(storage)?;
            let begin = Transaction::new_unchecked(db, TransactionBehavior::Immediate);
            // Restore the foreground timeout even if BEGIN was rejected.
            db.busy_timeout(super::storage::BUSY_TIMEOUT)
                .map_err(storage)?;
            let tx = match begin {
                Ok(tx) => tx,
                Err(e) if e.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) => {
                    return Ok(true);
                }
                Err(e) => return Err(storage(e)),
            };
            let deleted = prune(&tx, inner.settings.retention_days)?;
            let more =
                super::response_state::prune_batch(&tx, crate::now_ms() as i64).map_err(storage)?;
            tx.commit().map_err(storage)?;
            Ok(more || deleted == BATCH_SIZE)
        })();
        if result.is_err() {
            inner.storage_healthy = false;
        }
        result
    }

    pub fn prune_request_history(&self) -> Result<usize> {
        let mut inner = self.inner.lock().unwrap();
        let result = prune(&inner.db, inner.settings.retention_days);
        if result.is_err() {
            inner.storage_healthy = false;
        }
        result
    }

    pub fn set_retention(&self, revision: u64, days: u32) -> Result<usize> {
        if !(1..=365).contains(&days) {
            return Err(Error::new(
                "INVALID_INPUT",
                "请求记录保存时长应为 1–365 天的整数。",
            ));
        }
        let mut inner = self.inner.lock().unwrap();
        if inner.draining {
            return Err(Error::new("SERVICE_DRAINING", "服务正在退出，请稍后重试。"));
        }
        if inner.settings.revision != revision {
            return Err(Error::new(
                "CONFIG_CONFLICT",
                "配置已被其他操作更新，请刷新后重试。",
            ));
        }
        let mut next = inner.settings.clone();
        next.retention_days = days;
        next.revision += 1;
        let tx = inner.db.transaction().map_err(storage)?;
        let deleted = prune_all(&tx, days)?;
        tx.execute(
            "UPDATE settings SET document=?1 WHERE id=1",
            [serde_json::to_string(&next)?],
        )
        .map_err(storage)?;
        tx.commit().map_err(storage)?;
        inner.settings = next;
        inner.changed.notify_waiters();
        Ok(deleted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn busy_cleanup_defers_and_restores_foreground_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let ops = Operations::open(dir.path()).unwrap();
        let db = Connection::open(dir.path().join("operations.sqlite3")).unwrap();
        db.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(ops.maintenance_batch().unwrap());
        let guard = ops.inner.lock().unwrap();
        assert!(guard.storage_healthy);
        assert_eq!(
            guard
                .db
                .query_row("PRAGMA busy_timeout", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            500
        );
        assert!(ops.maintenance_batch().unwrap());
        drop(guard);
        db.execute_batch("ROLLBACK").unwrap();
        assert!(!ops.maintenance_batch().unwrap());
    }

    #[test]
    fn bulk_retention_preserves_survivors_and_rolls_back_on_settings_failure() {
        let dir = tempfile::tempdir().unwrap();
        let ops = Operations::open(dir.path()).unwrap();
        let db = Connection::open(dir.path().join("operations.sqlite3")).unwrap();
        db.execute_batch("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<5000)
            INSERT INTO requests(id,kind,action,status,started_at)
            SELECT CAST(i AS TEXT),'inference','responses','failed',0 FROM n;
            CREATE TRIGGER fail_settings BEFORE UPDATE ON settings BEGIN SELECT RAISE(ABORT,'test'); END;").unwrap();
        db.execute(
            "INSERT INTO requests(id,kind,action,status,started_at,input_tokens,parameter_handling)
            VALUES('keep','inference','responses','succeeded',?1,123,'[]')",
            [crate::now_ms() as i64],
        )
        .unwrap();
        let count = || {
            db.query_row("SELECT COUNT(*) FROM requests", [], |r| r.get::<_, i64>(0))
                .unwrap()
        };
        assert!(ops.set_retention(1, 7).is_err());
        assert_eq!(count(), 5001);
        db.execute_batch("DROP TRIGGER fail_settings;").unwrap();
        assert_eq!(ops.set_retention(1, 7).unwrap(), 5000);
        assert_eq!(count(), 1);
        assert!(db.query_row("SELECT EXISTS(SELECT 1 FROM requests WHERE id='keep' AND rowid=5001 AND input_tokens=123 AND parameter_handling='[]')",[],|r|r.get::<_,bool>(0)).unwrap());
    }
}

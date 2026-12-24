//! Request retention shares the admission lock and never removes active work.

use super::{Operations, storage};
use crate::error::{Error, Result};
use rusqlite::Connection;

const BATCH_SIZE: usize = 1000;

fn cutoff(days: u32) -> i64 {
    crate::now_ms().saturating_sub(u64::from(days) * 86_400_000) as i64
}

pub(super) fn prune(db: &Connection, days: u32) -> Result<usize> {
    delete_batch(db, cutoff(days))
}

fn delete_batch(db: &Connection, before: i64) -> Result<usize> {
    db.execute(
        "DELETE FROM requests WHERE rowid IN
         (SELECT rowid FROM requests WHERE started_at < ?1 AND status NOT IN ('running','queued')
          ORDER BY started_at LIMIT ?2)",
        rusqlite::params![before, BATCH_SIZE as i64],
    )
    .map_err(storage)
}

// Only clear the durable boundary with the last batch. Updating just the
// marker preserves unrelated policy changes made between batches.
fn reclaim_batch(tx: &rusqlite::Transaction<'_>, settings: &super::Settings) -> Result<usize> {
    let pending = settings.pending_history_cutoff;
    let deleted = delete_batch(
        tx,
        pending.unwrap_or_else(|| cutoff(settings.retention_days)),
    )?;
    if pending.is_some() && deleted < BATCH_SIZE {
        tx.execute(
            "UPDATE settings SET document=json_remove(document,'$.pendingHistoryCutoff') WHERE id=1",
            [],
        ).map_err(storage)?;
    }
    Ok(deleted)
}

pub(super) fn validate_days(days: u32) -> Result<()> {
    if !(1..=365).contains(&days) {
        return Err(Error::new(
            "INVALID_INPUT",
            "请求记录保存时长应为 1–365 天的整数。",
        ));
    }
    Ok(())
}

pub(super) fn stage_retention(tx: &Connection, next: &mut super::Settings) -> Result<usize> {
    // A longer retention period must never resurrect rows still on disk
    // after an interrupted cleanup. Small deletions stay one transaction.
    let before = cutoff(next.retention_days).max(next.pending_history_cutoff.unwrap_or_default());
    let deleted = delete_batch(tx, before)?;
    next.pending_history_cutoff = (deleted == BATCH_SIZE).then_some(before);
    Ok(deleted)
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
        let Ok(_cleanup) = self.history_cleanup.try_lock() else {
            return Ok(true);
        };
        let mut inner = match self.inner.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::WouldBlock) => return Ok(true),
            Err(std::sync::TryLockError::Poisoned(e)) => panic!("{e}"),
        };
        let result = (|| {
            let tx = {
                let db = &inner.db;
                db.busy_timeout(std::time::Duration::ZERO)
                    .map_err(storage)?;
                let begin = Transaction::new_unchecked(db, TransactionBehavior::Immediate);
                // Restore the foreground timeout even if BEGIN was rejected.
                db.busy_timeout(super::storage::BUSY_TIMEOUT)
                    .map_err(storage)?;
                match begin {
                    Ok(tx) => tx,
                    Err(e) if e.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) => {
                        return Ok(true);
                    }
                    Err(e) => return Err(storage(e)),
                }
            };
            let pending = inner.settings.pending_history_cutoff;
            let deleted = reclaim_batch(&tx, &inner.settings)?;
            let more =
                super::response_state::prune_batch(&tx, crate::now_ms() as i64).map_err(storage)?;
            tx.commit().map_err(storage)?;
            if pending.is_some() && deleted < BATCH_SIZE {
                inner.settings.pending_history_cutoff = None;
            }
            Ok(more || pending.is_some() || deleted == BATCH_SIZE)
        })();
        if result.is_err() {
            inner.storage_healthy = false;
        }
        result
    }

    pub fn prune_request_history(&self) -> Result<usize> {
        let _cleanup = self.history_cleanup.lock().unwrap();
        let mut inner = self.inner.lock().unwrap();
        let result = prune(&inner.db, inner.settings.retention_days);
        if result.is_err() {
            inner.storage_healthy = false;
        }
        result
    }

    pub fn set_retention(&self, revision: u64, days: u32) -> Result<usize> {
        // Serialize cleanup jobs only. Never wait for this gate with Inner held.
        let _cleanup = self.history_cleanup.lock().unwrap();
        let mut deleted = self.commit_retention(revision, days)?;
        if deleted == BATCH_SIZE {
            loop {
                // Let waiting admissions, stream checks and settlements run.
                std::thread::sleep(std::time::Duration::from_micros(250));
                let mut inner = self.inner.lock().unwrap();
                let tx = inner.db.unchecked_transaction().map_err(storage)?;
                let batch = reclaim_batch(&tx, &inner.settings)?;
                tx.commit().map_err(storage)?;
                deleted += batch;
                if batch < BATCH_SIZE {
                    inner.settings.pending_history_cutoff = None;
                    break;
                }
            }
        }
        Ok(deleted)
    }

    fn commit_retention(&self, revision: u64, days: u32) -> Result<usize> {
        validate_days(days)?;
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
        let deleted = stage_retention(&tx, &mut next)?;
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
    fn committed_boundary_hides_unreclaimed_rows_and_survives_restart_and_extension() {
        let dir = tempfile::tempdir().unwrap();
        let ops = Operations::open(dir.path()).unwrap();
        let db = Connection::open(dir.path().join("operations.sqlite3")).unwrap();
        let id = uuid::Uuid::new_v4();
        let account = uuid::Uuid::new_v4();
        let old = crate::now_ms() as i64 - 3 * 86_400_000;
        db.execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<3200)
            INSERT INTO requests(id,kind,action,status,started_at)
            SELECT CAST(i AS TEXT),'inference','responses','failed',?1 FROM n",
            [old],
        )
        .unwrap();
        db.execute(
            "INSERT INTO requests(id,account_id,kind,action,status,started_at,response_content)
                    VALUES(?1,?2,'inference','responses','failed',?3,'{}')",
            rusqlite::params![id.to_string(), account.to_string(), old + 1],
        )
        .unwrap();
        let query = || super::super::StatsQuery {
            from: Some(0),
            to: Some(old + 10),
            ..Default::default()
        };
        assert_eq!(ops.statistics(query()).unwrap()["summary"]["total"], 3201);
        assert_eq!(ops.commit_retention(1, 1).unwrap(), BATCH_SIZE);
        assert_eq!(ops.statistics(query()).unwrap()["summary"]["total"], 0);
        assert_eq!(ops.request_content(id).unwrap_err().code, "NOT_FOUND");
        assert_eq!(
            ops.account_metrics(super::super::AccountMetricsQuery {
                from: 0,
                to: old + 10,
                account_id: Some(account)
            })
            .unwrap()["accounts"],
            serde_json::json!([])
        );
        let count = || {
            db.query_row("SELECT COUNT(*) FROM requests", [], |r| r.get::<_, i64>(0))
                .unwrap()
        };
        assert_eq!(count(), 2201);
        ops.begin(None, None, "diagnostic", "between", false)
            .unwrap()
            .complete(Ok(()))
            .unwrap();
        drop(ops);
        let ops = Operations::open(dir.path()).unwrap();
        assert_eq!(count(), 1202);
        assert_eq!(ops.statistics(query()).unwrap()["summary"]["total"], 0);
        assert_eq!(ops.set_retention(2, 30).unwrap(), 1201);
        assert_eq!(count(), 1);
        assert!(
            ops.inner
                .lock()
                .unwrap()
                .settings
                .pending_history_cutoff
                .is_none()
        );
        assert_eq!(ops.statistics(query()).unwrap()["summary"]["total"], 0);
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

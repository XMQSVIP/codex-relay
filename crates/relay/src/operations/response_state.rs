//! Response routing fingerprints share the operations database and authorization lock.
use super::{Operations, storage};
use crate::error::Result;
use rusqlite::{Connection, params};
use serde_json::Value;

fn live_totals(db: &Connection, now: i64) -> rusqlite::Result<(i64, i64)> {
    db.query_row(
        "SELECT entries-expired, bytes-size FROM response_affinity_usage,
        (SELECT COUNT(*) expired, COALESCE(SUM(length(binding)+length(fingerprint)+160),0) size
         FROM response_affinities WHERE expires<=?1) WHERE id=1",
        [now],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
}

pub(super) fn prune_batch(db: &Connection, now: i64) -> rusqlite::Result<bool> {
    let deleted = db.execute(
        "DELETE FROM response_affinities WHERE rowid IN
        (SELECT rowid FROM response_affinities WHERE expires<=?1 ORDER BY expires LIMIT 256)",
        [now],
    )?;
    Ok(deleted == 256)
}

impl Operations {
    // Reads use a WAL snapshot outside admission. Expired rows do not
    // contribute to the public counters, even between maintenance batches.
    pub(crate) fn binding_totals(&self, now: i64) -> Result<(i64, i64)> {
        live_totals(&self.quota_db.lock().unwrap(), now).map_err(storage)
    }

    // Both native and direct-upstream writers enforce the same logical
    // budget in the insert transaction. Bound the work of deletion even
    // when a large number of fingerprints expire at once.
    pub(crate) fn binding_budget_exceeded(
        tx: &rusqlite::Transaction<'_>,
        budget: i64,
        now: i64,
    ) -> rusqlite::Result<bool> {
        let bytes: i64 = tx.query_row(
            "SELECT bytes FROM response_affinity_usage WHERE id=1",
            [],
            |r| r.get(0),
        )?;
        if bytes <= budget {
            return Ok(false);
        }
        prune_batch(tx, now)?;
        Ok(live_totals(tx, now)?.1 > budget)
    }

    // Keep the authorization read and fingerprint changes in one transaction.
    // The lock also keeps the in-memory group policy stable until commit.
    pub(crate) fn with_response_access<T>(
        &self,
        access: &super::ClientAccess,
        model: &str,
        work: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        let inner = self.inner.lock().unwrap();
        let tx = inner.db.unchecked_transaction().map_err(storage)?;
        super::api_keys::validate_access(&inner, access)?;
        if !access.allows(model) {
            return Err(crate::error::Error::new(
                "MODEL_NOT_ALLOWED",
                "此密钥未授权该模型。",
            ));
        }
        let result = work(&tx)?;
        tx.commit().map_err(storage)?;
        Ok(result)
    }
    // An in-flight upstream response must not recreate a binding after the
    // revoke/delete trigger cleared it. Keep the check and write under one lock.
    pub(crate) fn with_response_owner<T>(
        &self,
        access: &super::ClientAccess,
        work: impl FnOnce(&mut Connection) -> Result<T>,
    ) -> Result<T> {
        let mut inner = self.inner.lock().unwrap();
        super::api_keys::validate_access(&inner, access)?;
        work(&mut inner.db)
    }
    pub(crate) fn with_response_db<T>(
        &self,
        work: impl FnOnce(&mut Connection) -> Result<T>,
    ) -> Result<T> {
        work(&mut self.inner.lock().unwrap().db)
    }
    pub(crate) fn record_parameter_handling(&self, id: uuid::Uuid, notes: &[Value]) -> Result<()> {
        self.with_response_db(|db| {
            db.execute(
                "UPDATE requests SET parameter_handling=?1 WHERE id=?2",
                params![serde_json::to_string(notes)?, id.to_string()],
            )
            .map_err(storage)?;
            Ok(())
        })
    }
}

#[test]
fn binding_counters_are_read_only_and_pruning_is_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let ops = Operations::open(dir.path()).unwrap();
    let db = Connection::open(dir.path().join("operations.sqlite3")).unwrap();
    db.execute_batch(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<300)
       INSERT INTO response_affinities SELECT 'o','g','m',CAST(i AS TEXT),'a','abc',0 FROM n;
       INSERT INTO response_affinities VALUES('o','g','m','k','a','abc',9223372036854775807);",
    )
    .unwrap();
    let count = || {
        db.query_row("SELECT COUNT(*) FROM response_affinities", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap()
    };
    let _guard = ops.inner.lock().unwrap();
    assert_eq!(ops.binding_totals(1).unwrap(), (1, 164));
    assert_eq!(count(), 301);
    drop(_guard);
    ops.with_response_db(|db| {
        let tx = db.transaction().unwrap();
        assert!(!Operations::binding_budget_exceeded(&tx, 164, 1).unwrap());
        tx.commit().unwrap();
        Ok(())
    })
    .unwrap();
    assert_eq!(count(), 45);
    assert!(!ops.maintenance_batch().unwrap());
    assert_eq!(count(), 1);
    assert_eq!(ops.binding_totals(1).unwrap(), (1, 164));
}

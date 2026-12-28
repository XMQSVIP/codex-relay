//! Response routing fingerprints share the operations database and authorization lock.
use super::{Operations, storage};
use crate::error::Result;
use rusqlite::{Connection, params};
use serde_json::Value;

// No metadata writes on a fresh duplicate publication. Both dictionaries and
// the fingerprint must be changed in the same authorized transaction.
impl Operations {
    pub(crate) fn history_ids(
        tx: &rusqlite::Transaction<'_>,
        owner: &str,
        group: &str,
        model: &str,
        account: &str,
        provider: &[u8; 32],
    ) -> rusqlite::Result<(i64, i64)> {
        tx.prepare_cached("INSERT INTO response_scopes(owner,group_id,model) VALUES(?1,?2,?3) ON CONFLICT DO NOTHING")?.execute([owner,group,model])?;
        let scope = tx
            .prepare_cached(
                "SELECT id FROM response_scopes WHERE owner=?1 AND group_id=?2 AND model=?3",
            )?
            .query_row([owner, group, model], |r| r.get(0))?;
        tx.prepare_cached(
            "INSERT INTO response_routes(account,provider) VALUES(?1,?2) ON CONFLICT DO NOTHING",
        )?
        .execute(params![account, provider])?;
        let route = tx
            .prepare_cached("SELECT id FROM response_routes WHERE account=?1 AND provider=?2")?
            .query_row(params![account, provider], |r| r.get(0))?;
        Ok((scope, route))
    }
}

// Expired rows and any dictionaries with no remaining live references are
// invisible immediately, even when bounded maintenance has a backlog.
fn live_totals(db: &Connection, now: i64) -> rusqlite::Result<(i64, i64, i64)> {
    db.query_row(
        "WITH old AS (SELECT count(*) n,coalesce(sum(length(binding)+length(fingerprint)+160),0) size
                       FROM response_affinities WHERE expires<=?1),
         expired AS MATERIALIZED (SELECT scope,route FROM response_history WHERE expires<=?1),
         dead_scopes AS (SELECT coalesce(sum(80+length(CAST(model AS BLOB))),0) size FROM response_scopes s
            WHERE id IN (SELECT scope FROM expired) AND NOT EXISTS
            (SELECT 1 FROM response_history WHERE scope=s.id AND expires>?1)),
         dead_routes AS (SELECT count(*)*76 size FROM response_routes r WHERE id IN (SELECT route FROM expired)
            AND NOT EXISTS (SELECT 1 FROM response_history WHERE route=r.id AND expires>?1))
         SELECT a.entries-old.n,h.bytes+a.bytes-old.size-57*e.n-dead_scopes.size-dead_routes.size,h.entries-e.n
         FROM response_affinity_usage a,response_history_usage h,old,dead_scopes,dead_routes,
            (SELECT count(*) n FROM expired) e WHERE a.id=1 AND h.id=1",
        [now], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
    )
}

pub(super) fn prune_batch(db: &Connection, now: i64) -> rusqlite::Result<bool> {
    let direct = db.execute(
        "DELETE FROM response_affinities WHERE rowid IN
        (SELECT rowid FROM response_affinities WHERE expires<=?1 ORDER BY expires LIMIT 256)",
        [now],
    )?;
    let history = db.execute(
        "DELETE FROM response_history WHERE rowid IN
        (SELECT rowid FROM response_history WHERE expires<=?1 ORDER BY expires LIMIT ?2)",
        [now, 256 - direct as i64],
    )?;
    Ok(direct + history == 256)
}

impl Operations {
    // Shared by history fingerprints, upstream response IDs and search sessions.
    pub(crate) const RESPONSE_BINDING_TTL_MS: i64 = 15 * 86_400_000;
    // Coalesce renewals without extending retention beyond the configured TTL.
    pub(crate) const BINDING_RENEW_INTERVAL_MS: i64 = 3_600_000;

    // Reads use a WAL snapshot outside admission. Expired rows do not
    // contribute to the public counters, even between maintenance batches.
    pub(crate) fn binding_totals(&self, now: i64) -> Result<(i64, i64, i64)> {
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
            "SELECT bytes+(SELECT bytes FROM response_history_usage WHERE id=1) FROM response_affinity_usage WHERE id=1",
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
fn expired_history_releases_shared_routes_and_scopes_after_the_last_batch() {
    let db = Connection::open_in_memory().unwrap();
    super::schema::initialize(&db).unwrap();
    db.execute_batch(
        "INSERT INTO response_scopes VALUES(1,'o','g','m');
         INSERT INTO response_routes VALUES(1,'a',zeroblob(32));
         WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<257)
         INSERT INTO response_history SELECT 1,unhex('02'||printf('%064x',i)),1,i FROM n;",
    )
    .unwrap();
    assert_eq!(live_totals(&db, 256).unwrap(), (0, 57 + 81 + 76, 1));
    assert_eq!(live_totals(&db, 257).unwrap(), (0, 0, 0));
    assert!(prune_batch(&db, 257).unwrap());
    assert_eq!(live_totals(&db, 0).unwrap(), (0, 57 + 81 + 76, 1));
    assert!(!prune_batch(&db, 257).unwrap());
    assert_eq!(live_totals(&db, 0).unwrap(), (0, 0, 0));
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
    assert_eq!(ops.binding_totals(1).unwrap(), (1, 164, 0));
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
    assert_eq!(ops.binding_totals(1).unwrap(), (1, 164, 0));
}

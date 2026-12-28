//! Initialize and validate the current development database schema.
use super::storage;
use crate::error::{Error, Result};
use rusqlite::Connection;

fn unsupported() -> Error {
    Error::new(
        "DATABASE_SCHEMA",
        "这份运行数据的结构不受支持；原数据未改写。请使用受支持版本的数据目录。",
    )
}

// The deletion boundary and the rows it filters must come from the same WAL
// snapshot. Keep active and waiting records visible through every batch.
pub(super) fn initialize_history_view(db: &Connection) -> Result<()> {
    db.execute_batch(include_str!("history/view.sql"))
        .map_err(storage)
}

pub(super) fn initialize_debug_storage(db: &Connection) -> Result<()> {
    db.execute_batch(include_str!("debug/schema.sql"))
        .map_err(storage)
}

pub(super) fn initialize(db: &Connection) -> Result<()> {
    let version: u32 = db
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(storage)?;
    if version > 8 {
        return Err(Error::new(
            "DATABASE_VERSION",
            "数据库版本高于当前程序，请使用对应的新版本。",
        ));
    }
    let populated: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%')", [], |r|r.get(0)).map_err(storage)?;
    if version == 0 && !populated {
        let tx = db.unchecked_transaction().map_err(storage)?;
        tx.execute_batch(include_str!("schema.sql"))
            .map_err(storage)?;
        tx.execute_batch(include_str!("derived/schema.sql"))
            .map_err(storage)?;
        tx.execute_batch(include_str!("api_keys/schema.sql"))
            .map_err(storage)?;
        tx.execute_batch(include_str!("model_trace/schema.sql"))
            .map_err(storage)?;
        tx.execute_batch(include_str!("response_state/schema.sql"))
            .map_err(storage)?;
        tx.execute(
            "INSERT INTO settings(id,document) VALUES(1,?1)",
            [serde_json::to_string(&super::Settings::default())?],
        )
        .map_err(storage)?;
        return tx.commit().map_err(storage);
    }
    if version != 8 {
        return Err(unsupported());
    }
    for (table, columns) in [
        (
            "requests",
            "id,started_at,finished_at,kind,action,account_id,account_name,group_id,group_name,status,duration_ms,error_code,wait_ms,input_tokens,output_tokens,cached_input_tokens,reasoning_output_tokens,key_id,native_thread_id,native_turn_id,model,response_model,response_service_tier,model_outcome,failure_stage,cleanup_error_code,first_delta_ms,first_response_ms,delivery_status,key_name,reasoning_effort,user_agent,streaming,parameter_handling,scheduling,subagent_kind,service_tier,request_content,response_content,endpoint,client_transport,upstream_transport",
        ),
        (
            "api_keys",
            "id,name,prefix,secret_hash,group_id,models,state,created_at,expires_at,last_authenticated_at,revision,max_concurrency,secret,fast_mode",
        ),
        ("api_key_fallbacks", "key_id,priority,group_id"),
        ("model_trace_bundle", "id,payload,digest"),
        ("model_trace_update", "id,checked_at,available,error"),
        ("account_model_trace", "account_id,document"),
        ("native_capabilities", "account_id,document"),
        ("account_quotas", "account_id,document"),
        ("account_subscriptions", "account_id,document"),
        ("account_reset_automation", "account_id,document"),
        (
            "response_affinities",
            "owner,group_id,model,fingerprint,account,binding,expires",
        ),
        ("response_scopes", "id,owner,group_id,model"),
        ("response_routes", "id,account,provider"),
        ("response_history", "scope,fingerprint,route,expires"),
    ] {
        db.prepare(&format!("SELECT {columns} FROM {table} LIMIT 0"))
            .map_err(|_| unsupported())?;
    }
    db.query_row("SELECT document FROM settings WHERE id=1", [], |_| Ok(()))
        .map_err(|_| unsupported())?;
    let obsolete: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name IN ('audit','account_tasks'))",
            [],
            |r| r.get(0),
        )
        .map_err(storage)?;
    if obsolete {
        return Err(unsupported());
    }
    let mut object = db
        .prepare("SELECT 1 FROM sqlite_master WHERE type=?1 AND name=?2")
        .map_err(storage)?;
    for (kind, name) in [
        ("trigger", "response_key_delete"),
        ("trigger", "response_key_revoke"),
        ("trigger", "fallback_key_delete"),
        ("trigger", "affinity_insert"),
        ("trigger", "affinity_delete"),
        ("trigger", "affinity_update"),
        ("trigger", "scope_insert"),
        ("trigger", "scope_delete"),
        ("trigger", "route_insert"),
        ("trigger", "route_delete"),
        ("trigger", "history_insert"),
        ("trigger", "history_delete"),
        ("trigger", "history_replace"),
        ("trigger", "history_key_delete"),
        ("trigger", "history_key_revoke"),
        ("index", "history_expiry"),
        ("index", "history_route"),
        ("index", "fallback_group"),
        ("index", "response_affinity_lookup"),
        ("index", "request_inference_usage"),
        ("index", "request_inference_recent"),
    ] {
        if !object.exists([kind, name]).map_err(storage)? {
            return Err(unsupported());
        }
    }
    for table in ["response_affinity_usage", "response_history_usage"] {
        db.query_row(
            &format!("SELECT entries,bytes FROM {table} WHERE id=1"),
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .map_err(|_| unsupported())?;
    }
    let mut keys = db
        .prepare("SELECT secret,prefix FROM api_keys")
        .map_err(storage)?;
    let mut rows = keys.query([]).map_err(storage)?;
    while let Some(row) = rows.next().map_err(storage)? {
        let secret = row
            .get_ref(0)
            .map_err(storage)?
            .as_str()
            .map_err(|_| unsupported())?;
        let prefix = row
            .get_ref(1)
            .map_err(storage)?
            .as_str()
            .map_err(|_| unsupported())?;
        if !super::api_keys::valid_stored_key(secret, prefix) {
            return Err(unsupported());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn current() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        initialize(&db).unwrap();
        db.execute_batch("INSERT INTO requests(id,started_at,kind,action,status) VALUES('old',1,'inference','responses','succeeded');").unwrap();
        db
    }
    #[test]
    fn initializes_an_empty_database() {
        let db = Connection::open_in_memory().unwrap();
        initialize(&db).unwrap();
        initialize(&db).unwrap();
        db.prepare("SELECT service_tier,response_service_tier FROM requests")
            .unwrap();
        assert_eq!(
            db.pragma_query_value::<u32, _>(None, "user_version", |r| r.get(0))
                .unwrap(),
            8
        );
    }

    #[test]
    fn older_database_is_rejected_without_updating_the_version_or_data() {
        let db = current();
        db.execute_batch("PRAGMA user_version=7;").unwrap();
        let before = db.total_changes();
        assert_eq!(initialize(&db).unwrap_err().code, "DATABASE_SCHEMA");
        assert_eq!(db.total_changes(), before);
        assert_eq!(
            db.pragma_query_value::<u32, _>(None, "user_version", |r| r.get(0))
                .unwrap(),
            7
        );
    }

    #[test]
    fn incomplete_databases_are_rejected_without_adding_objects() {
        for mutation in [
            "DELETE FROM settings;",
            "DROP TABLE api_key_fallbacks;",
            "DROP INDEX fallback_group;",
            "DROP TRIGGER fallback_key_delete;",
            "DROP TABLE model_trace_bundle;",
            "DROP TABLE model_trace_update;",
            "DROP TABLE account_model_trace;",
            "DROP TABLE response_history;",
            "DROP INDEX history_route;",
            "DROP TRIGGER history_replace;",
            "DELETE FROM response_history_usage;",
            "DROP TABLE response_affinity_usage; DROP TRIGGER affinity_insert;
             DROP TRIGGER affinity_delete; DROP TRIGGER affinity_update;
             DROP INDEX response_affinity_lookup; DROP INDEX request_inference_usage;
             DROP INDEX request_inference_recent;",
        ] {
            let db = current();
            db.execute_batch(mutation).unwrap();
            let version = || {
                db.pragma_query_value::<i64, _>(None, "schema_version", |r| r.get(0))
                    .unwrap()
            };
            let before = version();
            let changes = db.total_changes();
            assert_eq!(initialize(&db).unwrap_err().code, "DATABASE_SCHEMA");
            assert_eq!(version(), before);
            assert_eq!(db.total_changes(), changes);
            assert!(
                db.prepare("SELECT 1 FROM requests WHERE id='old'")
                    .unwrap()
                    .exists([])
                    .unwrap()
            );
        }
    }

    #[test]
    fn binding_totals_follow_existing_rows_updates_and_rollback() {
        let db = current();
        db.execute_batch("INSERT INTO response_affinities VALUES ('o','g','m','k','a','abc',1)")
            .unwrap();
        initialize(&db).unwrap();
        let totals = || {
            db.query_row(
                "SELECT entries,bytes FROM response_affinity_usage WHERE id=1",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )
            .unwrap()
        };
        assert_eq!(totals(), (1, 164));
        db.execute_batch(
            "UPDATE response_affinities SET expires=2;
            INSERT INTO response_affinities VALUES ('o','g','m','k','a','xyz12',3)
            ON CONFLICT(owner,group_id,model,fingerprint) DO UPDATE SET binding=excluded.binding",
        )
        .unwrap();
        assert_eq!(totals(), (1, 166));
        db.execute_batch("BEGIN; DELETE FROM response_affinities;")
            .unwrap();
        assert_eq!(totals(), (0, 0));
        db.execute_batch("ROLLBACK;").unwrap();
        assert_eq!(totals(), (1, 166));
        db.execute_batch("DROP TRIGGER affinity_update;").unwrap();
        assert_eq!(initialize(&db).unwrap_err().code, "DATABASE_SCHEMA");
    }

    #[test]
    fn current_schema_is_validated_without_modifying_rows() {
        let db = current();
        initialize(&db).unwrap();
        initialize(&db).unwrap();
        assert_eq!(
            db.pragma_query_value::<u32, _>(None, "user_version", |r| r.get(0))
                .unwrap(),
            8
        );
        let record: (String, Option<String>) = db
            .query_row(
                "SELECT status,scheduling FROM requests WHERE id='old'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(record, ("succeeded".into(), None));
    }
    #[test]
    fn invalid_or_future_schemas_are_not_modified() {
        let db = current();
        db.execute_batch("DROP TRIGGER response_key_delete;")
            .unwrap();
        assert_eq!(initialize(&db).unwrap_err().code, "DATABASE_SCHEMA");
        assert_eq!(
            db.pragma_query_value::<u32, _>(None, "user_version", |r| r.get(0))
                .unwrap(),
            8
        );
        assert!(
            db.prepare("SELECT request_content,response_content FROM requests")
                .is_ok()
        );
        db.execute_batch("PRAGMA user_version=9;").unwrap();
        assert_eq!(initialize(&db).unwrap_err().code, "DATABASE_VERSION");
    }

    #[test]
    fn missing_first_response_is_rejected_without_rebuilding_data() {
        let db = current();
        db.execute_batch("ALTER TABLE requests DROP COLUMN first_response_ms;")
            .unwrap();
        assert_eq!(initialize(&db).unwrap_err().code, "DATABASE_SCHEMA");
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM requests", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn missing_request_columns_are_rejected_without_rebuilding_data() {
        for column in ["response_service_tier", "reasoning_output_tokens"] {
            let db = current();
            db.execute_batch(&format!("ALTER TABLE requests DROP COLUMN {column};"))
                .unwrap();
            assert_eq!(initialize(&db).unwrap_err().code, "DATABASE_SCHEMA");
            assert_eq!(
                db.query_row("SELECT status FROM requests WHERE id='old'", [], |row| {
                    row.get::<_, String>(0)
                })
                .unwrap(),
                "succeeded"
            );
            assert!(
                db.prepare(&format!("SELECT {column} FROM requests"))
                    .is_err()
            );
        }
    }

    #[test]
    fn missing_or_invalid_subscription_table_is_rejected_without_repair() {
        for mutation in [
            "DROP TABLE account_subscriptions;",
            "ALTER TABLE account_subscriptions RENAME COLUMN document TO obsolete;",
        ] {
            let db = current();
            db.execute_batch(mutation).unwrap();
            assert_eq!(initialize(&db).unwrap_err().code, "DATABASE_SCHEMA");
            assert_eq!(
                db.query_row("SELECT status FROM requests WHERE id='old'", [], |r| {
                    r.get::<_, String>(0)
                })
                .unwrap(),
                "succeeded"
            );
            assert!(
                db.prepare("SELECT document FROM account_subscriptions")
                    .is_err()
            );
        }
    }
}

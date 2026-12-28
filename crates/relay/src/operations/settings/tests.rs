use super::*;
use serde_json::json;

#[tokio::test]
async fn group_member_changes_are_atomic_and_preserve_other_memberships() {
    let dir = tempfile::tempdir().unwrap();
    let ops = Operations::open(dir.path()).unwrap();
    let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    ops.register_accounts(&[(a, "a".into()), (b, "b".into()), (c, "c".into())])
        .unwrap();
    let revision = || ops.snapshot()["revision"].as_u64().unwrap();
    let group = ops
        .save_group(
            None,
            GroupInput {
                models: None,
                denied_models: None,
                revision: revision(),
                name: "team".into(),
                enabled: true,
            },
        )
        .unwrap();
    let base = revision();
    for (add, remove, code) in [
        (vec![a, a], vec![], "INVALID_INPUT"),
        (vec![a], vec![a], "INVALID_INPUT"),
        (vec![a, Uuid::new_v4()], vec![], "NOT_FOUND"),
        (vec![a, DESKTOP_ACCOUNT], vec![], "INVALID_INPUT"),
        (vec![], vec![], "INVALID_INPUT"),
    ] {
        assert_eq!(
            ops.update_group_members(group, base, &add, &remove)
                .unwrap_err()
                .code,
            code
        );
        assert_eq!(revision(), base);
    }
    let busy = ops
        .acquire(Some(b), None, "management", "check")
        .await
        .unwrap();
    ops.update_group_members(group, base, &[a, b], &[]).unwrap();
    assert_eq!(revision(), base + 1);
    assert_eq!(ops.snapshot()["groups"][1]["memberCount"], 2);
    drop(busy);
    assert_eq!(
        ops.update_group_members(group, base, &[], &[a])
            .unwrap_err()
            .code,
        "CONFIG_CONFLICT"
    );
    assert_eq!(
        ops.update_group_members(DEFAULT_GROUP, revision(), &[], &[a, c])
            .unwrap_err()
            .code,
        "INVALID_INPUT"
    );
    assert_eq!(ops.snapshot()["groups"][0]["memberCount"], 3);
    ops.update_group_members(group, revision(), &[c], &[a, b])
        .unwrap();
    ops.begin_account_delete(b, revision()).unwrap();
    let base = revision();
    assert_eq!(
        ops.update_group_members(group, base, &[a, b], &[])
            .unwrap_err()
            .code,
        "BUSY"
    );
    assert_eq!(revision(), base);
    assert_eq!(ops.snapshot()["groups"][1]["memberCount"], 1);
    drop(ops);
    let saved = Operations::open(dir.path()).unwrap().snapshot();
    assert_eq!(saved["accounts"][0]["groupIds"], json!([DEFAULT_GROUP]));
    assert_eq!(saved["accounts"][1]["groupIds"], json!([DEFAULT_GROUP]));
    assert_eq!(
        saved["accounts"][2]["groupIds"],
        json!([DEFAULT_GROUP, group])
    );
}

#[test]
fn failed_account_cleanup_keeps_the_deletion_pending_for_retry() {
    let dir = tempfile::tempdir().unwrap();
    let ops = Operations::open(dir.path()).unwrap();
    let id = Uuid::new_v4();
    ops.register_accounts(&[(id, "deleting".into())]).unwrap();
    let revision = ops.snapshot()["revision"].as_u64().unwrap();
    ops.begin_account_delete(id, revision).unwrap();
    let revision = ops.snapshot()["revision"].as_u64().unwrap();
    {
        let inner = ops.inner.lock().unwrap();
        inner.db.execute(
            "INSERT INTO response_affinities VALUES ('owner','group','model','fingerprint',?1,'{}',1)",
            [id.to_string()],
        ).unwrap();
        inner.db.execute_batch("CREATE TRIGGER reject_affinity_delete BEFORE DELETE ON response_affinities BEGIN SELECT RAISE(ABORT, 'fixture'); END;")
            .unwrap();
    }
    assert_eq!(
        ops.finish_account_delete(id).unwrap_err().code,
        "OPERATIONS_STORAGE"
    );
    assert_eq!(ops.pending_account_deletions(), vec![id]);
    assert_eq!(ops.snapshot()["revision"], revision);
    drop(ops);
    let reopened = Operations::open(dir.path()).unwrap();
    assert_eq!(reopened.pending_account_deletions(), vec![id]);
    assert_eq!(reopened.snapshot()["revision"], revision);
    reopened
        .inner
        .lock()
        .unwrap()
        .db
        .execute_batch("DROP TRIGGER reject_affinity_delete;")
        .unwrap();
    reopened.finish_account_delete(id).unwrap();
    assert!(reopened.pending_account_deletions().is_empty());
    assert!(
        reopened.snapshot()["accounts"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let count: i64 = reopened
        .inner
        .lock()
        .unwrap()
        .db
        .query_row("SELECT COUNT(*) FROM response_affinities", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 0);
}

#[test]
fn connection_edits_validate_and_commit_with_retention_as_one_revision() {
    let dir = tempfile::tempdir().unwrap();
    let ops = Operations::open(dir.path()).unwrap();
    let db = rusqlite::Connection::open(dir.path().join("operations.sqlite3")).unwrap();
    db.execute_batch("INSERT INTO requests(id,kind,action,status,started_at) VALUES('old','inference','responses','failed',0);
        CREATE TRIGGER fail_settings BEFORE UPDATE ON settings BEGIN SELECT RAISE(ABORT,'test'); END;").unwrap();
    let count = || {
        db.query_row("SELECT COUNT(*) FROM requests", [], |r| r.get::<_, i64>(0))
            .unwrap()
    };
    let edit = || json!({"revision":1,"queueLimit":12,"queueTimeoutSeconds":4,"retentionDays":7,"requestBodyLimitMiB":0});
    let save = |body| ops.set_connection(serde_json::from_value(body).unwrap());
    let initial = ops.console_snapshot(ConsoleView::Connection, None);
    let mut routes = ops.inner.lock().unwrap().route_changes.subscribe();
    assert_eq!(save(edit()).unwrap_err().code, "OPERATIONS_STORAGE");
    db.execute_batch("DROP TRIGGER fail_settings;").unwrap();
    for invalid in [
        json!({"globalLimitAuto":false}),
        json!({"queueLimit":0}),
        json!({"nativeAffinityTtlHours":5}),
        json!({"retentionDays":366}),
        json!({"modelMappings":[{"source":"x","target":"x"}]}),
        json!({"schedule":{"model":"missing","enabled":false,"intervalHours":1},"autoUpdate":true}),
    ] {
        let mut body = edit();
        body.as_object_mut()
            .unwrap()
            .extend(invalid.as_object().unwrap().clone());
        assert_eq!(save(body).unwrap_err().code, "INVALID_INPUT");
    }
    assert!(
        serde_json::from_value::<ConnectionInput>(
            json!({"revision":1,"retentionDays":1,"modelMappings":null})
        )
        .is_err()
    );
    assert_eq!(
        save(json!({"revision":1})).unwrap_err().code,
        "INVALID_INPUT"
    );
    assert_eq!(
        save(json!({"revision":0,"retentionDays":1}))
            .unwrap_err()
            .code,
        "CONFIG_CONFLICT"
    );
    assert_eq!(ops.console_snapshot(ConsoleView::Connection, None), initial);
    assert_eq!(count(), 1);
    save(edit()).unwrap();
    assert!(matches!(
        routes.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
    assert_eq!(count(), 0);
    assert_eq!(save(edit()).unwrap_err().code, "CONFIG_CONFLICT");
    drop(ops);
    let saved = Operations::open(dir.path())
        .unwrap()
        .console_snapshot(ConsoleView::Connection, None);
    assert_eq!(saved["revision"], 2);
    assert_eq!(saved["queueLimit"], 12);
    assert_eq!(saved["retentionDays"], 7);
    assert_eq!(saved["requestBodyLimitMiB"], 0);
    assert_eq!(saved["modelTrace"], initial["modelTrace"]);
}

#[test]
fn stored_settings_require_current_fields() {
    let current = serde_json::to_value(super::Settings::default()).unwrap();
    for field in [
        "nativeAffinityWaitSeconds",
        "requestBodyLimitMiB",
        "modelTrace",
        "modelTraceAutoUpdate",
        "modelTraceSkipDegraded",
    ] {
        let mut settings = current.clone();
        settings.as_object_mut().unwrap().remove(field).unwrap();
        assert!(serde_json::from_value::<super::Settings>(settings).is_err());
    }
    for field in ["models", "deniedModels"] {
        let mut settings = current.clone();
        settings["groups"][0]
            .as_object_mut()
            .unwrap()
            .remove(field)
            .unwrap();
        assert!(serde_json::from_value::<super::Settings>(settings).is_err());
    }
}

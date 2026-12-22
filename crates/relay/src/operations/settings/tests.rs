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

use codex_relay::operations::{ApiKeyCreate, ApiKeyUpdate, DEFAULT_GROUP, GroupInput, Operations};
use rusqlite::params;
use uuid::Uuid;

fn input(group_id: Uuid) -> ApiKeyCreate {
    ApiKeyCreate {
        denied_models: vec![],
        fast_mode: false,
        name: "客户端 A".into(),
        group_ids: vec![group_id],
        models: vec!["model-a".into(), "model-a".into(), "model-b".into()],
        expires_in_days: Some(30),
        max_concurrency: 0,
    }
}

#[test]
fn fast_mode_is_default_off_revisioned_persistent_and_portable() {
    use serde_json::json;
    let temp = tempfile::tempdir().unwrap();
    let ops = Operations::open(temp.path()).unwrap();
    let key = ops.create_api_key(input(DEFAULT_GROUP)).unwrap();
    assert!(!key.key.fast_mode);
    assert!(!ops.authenticate_api_key(&key.secret).unwrap().fast_mode);
    let updated = ops
        .update_api_key(
            key.key.id,
            serde_json::from_value(json!({"revision":1,"fastMode":true})).unwrap(),
        )
        .unwrap();
    assert!(updated.fast_mode);
    assert_eq!(updated.revision, 2);
    assert_eq!(
        ops.update_api_key(
            key.key.id,
            serde_json::from_value(json!({"revision":1,"fastMode":false})).unwrap()
        )
        .unwrap_err()
        .code,
        "CONFIG_CONFLICT"
    );
    let renamed = ops
        .update_api_key(
            key.key.id,
            serde_json::from_value(json!({"revision":2,"name":"renamed"})).unwrap(),
        )
        .unwrap();
    assert!(renamed.fast_mode);
    let backup = serde_json::to_value(ops.export_api_keys().unwrap()).unwrap();
    assert_eq!(backup["keys"][0]["fastMode"], true);
    drop(ops);
    let ops = Operations::open(temp.path()).unwrap();
    assert!(ops.authenticate_api_key(&key.secret).unwrap().fast_mode);
    assert_eq!(
        ops.list_api_keys().unwrap()[0].secret.as_deref(),
        Some(key.secret.as_str())
    );
    let destination = tempfile::tempdir().unwrap();
    let imported = Operations::open(destination.path()).unwrap();
    imported
        .import_api_keys(serde_json::from_value(json!({"backup":backup})).unwrap())
        .unwrap();
    assert!(
        imported
            .authenticate_api_key(&key.secret)
            .unwrap()
            .fast_mode
    );
    let off = ops
        .update_api_key(
            key.key.id,
            serde_json::from_value(json!({"revision":renamed.revision,"fastMode":false})).unwrap(),
        )
        .unwrap();
    assert!(!off.fast_mode);
    assert!(!ops.authenticate_api_key(&key.secret).unwrap().fast_mode);
    let mut legacy = serde_json::to_value(ops.export_api_keys().unwrap()).unwrap();
    legacy["keys"][0]
        .as_object_mut()
        .unwrap()
        .remove("fastMode");
    assert!(
        serde_json::from_value::<codex_relay::operations::ApiKeyImport>(json!({"backup":legacy}))
            .is_err()
    );
}
fn update(revision: u64, state: &str) -> ApiKeyUpdate {
    ApiKeyUpdate {
        revision,
        state: Some(state.into()),
        ..Default::default()
    }
}
#[test]
fn full_secrets_are_retrievable_across_restart_and_auth_still_uses_hashes() {
    let temp = tempfile::tempdir().unwrap();
    let ops = Operations::open(temp.path()).unwrap();
    let created = ops.create_api_key(input(DEFAULT_GROUP)).unwrap();
    assert_eq!(created.key.models, ["model-a", "model-b"]);
    assert!(
        ops.authenticate_api_key(&created.secret)
            .unwrap()
            .allows("model-a")
    );
    assert!(
        !ops.authenticate_api_key(&created.secret)
            .unwrap()
            .allows("MODEL-A")
    );
    assert_eq!(
        ops.authenticate_api_key(&"a".repeat(64)).unwrap_err().code,
        "INVALID_API_KEY"
    );
    let listing = serde_json::to_string(&ops.list_api_keys().unwrap()).unwrap();
    assert!(listing.contains(&created.secret));
    assert!(!listing.contains("secret_hash"));
    assert!(
        ops.list_api_keys().unwrap()[0]
            .last_authenticated_at
            .is_some()
    );
    drop(ops);
    let ops = Operations::open(temp.path()).unwrap();
    assert_eq!(
        ops.authenticate_api_key(&created.secret).unwrap().key_id,
        created.key.id
    );
    assert_eq!(
        ops.list_api_keys().unwrap()[0].secret.as_deref(),
        Some(created.secret.as_str())
    );
}
#[test]
fn pause_revocation_expiry_and_stale_edits_take_effect_immediately() {
    let temp = tempfile::tempdir().unwrap();
    let ops = Operations::open(temp.path()).unwrap();
    let key = ops.create_api_key(input(DEFAULT_GROUP)).unwrap();
    let paused = ops.update_api_key(key.key.id, update(1, "paused")).unwrap();
    assert_eq!(
        ops.authenticate_api_key(&key.secret).unwrap_err().code,
        "INVALID_API_KEY"
    );
    assert_eq!(
        ops.update_api_key(key.key.id, update(1, "active"))
            .unwrap_err()
            .code,
        "CONFIG_CONFLICT"
    );
    let resumed = ops
        .update_api_key(key.key.id, update(paused.revision, "active"))
        .unwrap();
    assert!(ops.authenticate_api_key(&key.secret).is_ok());
    let revoked = ops
        .update_api_key(key.key.id, update(resumed.revision, "revoked"))
        .unwrap();
    assert_eq!(
        ops.authenticate_api_key(&key.secret).unwrap_err().code,
        "INVALID_API_KEY"
    );
    assert!(
        ops.update_api_key(key.key.id, update(revoked.revision, "active"))
            .is_err()
    );
    assert_eq!(
        ops.update_api_key(key.key.id, update(1, "revoked"))
            .unwrap()
            .revision,
        revoked.revision
    );
    let expired = ops.create_api_key(input(DEFAULT_GROUP)).unwrap();
    rusqlite::Connection::open(temp.path().join("operations.sqlite3"))
        .unwrap()
        .execute(
            "UPDATE api_keys SET expires_at=0 WHERE id=?1",
            [expired.key.id.to_string()],
        )
        .unwrap();
    assert_eq!(
        ops.authenticate_api_key(&expired.secret).unwrap_err().code,
        "INVALID_API_KEY"
    );
    assert!(
        ops.list_api_keys()
            .unwrap()
            .iter()
            .any(|k| k.id == expired.key.id && k.state == "expired")
    );
    assert!(
        ops.update_api_key(expired.key.id, update(1, "active"))
            .is_err()
    );
}
#[test]
fn group_permissions_prevent_deletion_until_bound_keys_are_retired() {
    let temp = tempfile::tempdir().unwrap();
    let ops = Operations::open(temp.path()).unwrap();
    let group = ops
        .save_group(
            None,
            GroupInput {
                models: None,
                denied_models: None,
                revision: 1,
                name: "测试组".into(),
                enabled: true,
            },
        )
        .unwrap();
    let key = ops.create_api_key(input(group)).unwrap();
    assert_eq!(
        ops.authenticate_api_key(&key.secret).unwrap().group_id,
        group
    );
    assert_eq!(ops.delete_group(group, 2).unwrap_err().code, "BUSY");
    ops.update_api_key(key.key.id, update(1, "paused")).unwrap();
    assert_eq!(ops.delete_group(group, 2).unwrap_err().code, "BUSY");
    ops.update_api_key(key.key.id, update(2, "active")).unwrap();
    ops.save_group(
        Some(group),
        GroupInput {
            models: None,
            denied_models: None,
            revision: 2,
            name: "测试组".into(),
            enabled: false,
        },
    )
    .unwrap();
    assert_eq!(
        ops.authenticate_api_key(&key.secret).unwrap_err().code,
        "API_KEY_GROUP_DISABLED"
    );
    assert!(ops.create_api_key(input(group)).is_err());
    ops.update_api_key(key.key.id, update(3, "revoked"))
        .unwrap();
    ops.delete_group(group, 3).unwrap();
    assert_eq!(
        ops.authenticate_api_key(&key.secret).unwrap_err().code,
        "INVALID_API_KEY"
    );
}
#[test]
fn malformed_scopes_are_rejected_and_storage_failure_does_not_authenticate() {
    let temp = tempfile::tempdir().unwrap();
    let ops = Operations::open(temp.path()).unwrap();
    for models in [
        vec!["*".into()],
        vec!["a\nb".into()],
        vec!["$(cmd)".into()],
        vec!["a".repeat(129)],
    ] {
        let mut bad = input(DEFAULT_GROUP);
        bad.models = models;
        assert!(ops.create_api_key(bad).is_err());
    }
    let key = ops.create_api_key(input(DEFAULT_GROUP)).unwrap();
    let db = rusqlite::Connection::open(temp.path().join("operations.sqlite3")).unwrap();
    db.execute("CREATE TRIGGER fail_auth BEFORE UPDATE ON api_keys BEGIN SELECT RAISE(FAIL,'storage unavailable'); END", []).unwrap();
    assert_eq!(
        ops.authenticate_api_key(&key.secret).unwrap_err().code,
        "OPERATIONS_STORAGE"
    );
    assert_eq!(ops.snapshot()["storageHealthy"], false);
    db.execute("DROP TRIGGER fail_auth", []).unwrap();
    db.execute(
        "UPDATE api_keys SET expires_at=?1 WHERE id=?2",
        params![0, key.key.id.to_string()],
    )
    .unwrap();
    assert!(ops.authenticate_api_key(&key.secret).is_err());
}

#[test]
fn optional_scope_and_permanent_key_survive_restart_and_remain_revocable() {
    let temp = tempfile::tempdir().unwrap();
    let ops = Operations::open(temp.path()).unwrap();
    let request: ApiKeyCreate =
        serde_json::from_value(serde_json::json!({"name":"permanent","groupIds":[DEFAULT_GROUP]}))
            .unwrap();
    let key = ops.create_api_key(request).unwrap();
    assert!(key.key.models.is_empty());
    assert_eq!(key.key.expires_at, None);
    assert_eq!(
        serde_json::to_value(&key.key).unwrap()["expiresAt"],
        serde_json::Value::Null
    );
    drop(ops);
    let ops = Operations::open(temp.path()).unwrap();
    let access = ops.authenticate_api_key(&key.secret).unwrap();
    assert!(access.allows("new-model"));
    assert!(ops.inference_models(Some(&access)).is_empty());
    assert!(ops.inference_route(access.group_id, "new-model").is_err());
    let paused = ops.update_api_key(key.key.id, update(1, "paused")).unwrap();
    assert!(ops.authenticate_api_key(&key.secret).is_err());
    let resumed = ops
        .update_api_key(key.key.id, update(paused.revision, "active"))
        .unwrap();
    assert!(ops.authenticate_api_key(&key.secret).is_ok());
    ops.update_api_key(key.key.id, update(resumed.revision, "revoked"))
        .unwrap();
    assert!(ops.authenticate_api_key(&key.secret).is_err());
}

#[test]
fn hash_only_key_data_is_rejected_without_rewriting_it() {
    let dir = tempfile::tempdir().unwrap();
    let ops = Operations::open(dir.path()).unwrap();
    ops.create_api_key(input(DEFAULT_GROUP)).unwrap();
    drop(ops);
    let db = rusqlite::Connection::open(dir.path().join("operations.sqlite3")).unwrap();
    db.execute("UPDATE api_keys SET secret=NULL", []).unwrap();
    assert_eq!(
        Operations::open(dir.path()).err().unwrap().code,
        "DATABASE_SCHEMA"
    );
    assert_eq!(
        db.query_row(
            "SELECT COUNT(*) FROM api_keys WHERE secret IS NULL",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
}

#[test]
fn editing_model_scope_preserves_identity_and_only_changes_revision_for_new_permissions() {
    use serde_json::json;
    let temp = tempfile::tempdir().unwrap();
    let ops = Operations::open(temp.path()).unwrap();
    let key = ops.create_api_key(input(DEFAULT_GROUP)).unwrap();
    let id = key.key.id;
    let edit = |revision, models| ApiKeyUpdate {
        revision,
        models: Some(models),
        ..Default::default()
    };
    let unchanged = ops
        .update_api_key(
            id,
            edit(
                1,
                vec!["model-b".into(), "model-a".into(), "model-b".into()],
            ),
        )
        .unwrap();
    assert_eq!(unchanged.revision, 1);
    for invalid in [
        vec!["".into()],
        vec!["bad model".into()],
        vec!["*".into()],
        vec!["a".repeat(129)],
        (0..33).map(|i| i.to_string()).collect(),
    ] {
        assert_eq!(
            ops.update_api_key(id, edit(1, invalid)).unwrap_err().code,
            "INVALID_INPUT"
        );
    }
    let prior = ops.authenticate_api_key(&key.secret).unwrap();
    let changed = ops
        .update_api_key(id, edit(1, vec!["vendor/c:1".into()]))
        .unwrap();
    assert_eq!(changed.revision, 2);
    assert_eq!(changed.prefix, key.key.prefix);
    assert_eq!(changed.expires_at, key.key.expires_at);
    assert_eq!(changed.created_at, key.key.created_at);
    assert!(changed.secret.is_none());
    assert!(ops.revalidate_api_key(&prior).is_err());
    assert_eq!(
        ops.update_api_key(id, edit(1, vec![])).unwrap_err().code,
        "CONFIG_CONFLICT"
    );
    drop(ops);
    let ops = Operations::open(temp.path()).unwrap();
    let access = ops.authenticate_api_key(&key.secret).unwrap();
    assert_eq!(access.key_id, id);
    assert!(access.allows("vendor/c:1"));
    assert!(!access.allows("model-a"));
    let backup = serde_json::to_value(ops.export_api_keys().unwrap()).unwrap();
    assert_eq!(backup["keys"][0]["models"], json!(["vendor/c:1"]));
    assert_eq!(backup["keys"][0]["secret"], key.secret);
    let paused = ops.update_api_key(id, update(2, "paused")).unwrap();
    assert_eq!(paused.models, ["vendor/c:1"]);
    let cleared = ops.update_api_key(id, edit(3, vec![])).unwrap();
    assert_eq!(cleared.state, "paused");
    assert!(ops.authenticate_api_key(&key.secret).is_err());
    ops.update_api_key(id, update(4, "active")).unwrap();
    assert!(ops.authenticate_api_key(&key.secret).unwrap().allows("any"));
    ops.update_api_key(id, update(5, "revoked")).unwrap();
    assert_eq!(
        ops.update_api_key(id, edit(6, vec!["a".into()]))
            .unwrap_err()
            .code,
        "CONFIG_CONFLICT"
    );
}

#[test]
fn model_lists_intersect_survive_reload_and_follow_current_group() {
    use serde_json::json;
    let temp = tempfile::tempdir().unwrap();
    let ops = Operations::open(temp.path()).unwrap();
    let mut config = input(DEFAULT_GROUP);
    config.denied_models = vec!["model-b".into(), "model-b".into()];
    let key = ops.create_api_key(config).unwrap();
    assert_eq!(key.key.denied_models, ["model-b"]);
    let old = ops.authenticate_api_key(&key.secret).unwrap();
    assert!(old.allows("model-a") && !old.allows("model-b"));
    let save = |body: serde_json::Value| {
        let mut body = body;
        body["revision"] = ops.snapshot()["revision"].clone();
        ops.save_group(Some(DEFAULT_GROUP), serde_json::from_value(body).unwrap())
    };
    assert!(save(json!({"name":"test","enabled":true,"deniedModels":["bad*"]})).is_err());
    save(json!({"name":"test","enabled":true,"models":["model-a","model-b","model-c"],"deniedModels":["model-a"]})).unwrap();
    assert!(ops.revalidate_api_key(&old).is_err());
    save(json!({"name":"renamed","enabled":true})).unwrap();
    drop(ops);
    let ops = Operations::open(temp.path()).unwrap();
    let access = ops.authenticate_api_key(&key.secret).unwrap();
    for model in ["model-a", "model-b", "model-c", "other"] {
        assert!(!access.allows(model));
    }
    let update = |body| {
        ops.update_api_key(key.key.id, serde_json::from_value(body).unwrap())
            .unwrap()
    };
    update(json!({"revision":1,"models":[]}));
    let open = ops.authenticate_api_key(&key.secret).unwrap();
    assert!(!open.allows("model-a") && !open.allows("model-b") && open.allows("model-c"));
    assert!(!open.allows("MODEL-C"));
    let backup = serde_json::to_value(ops.export_api_keys().unwrap()).unwrap();
    let dest = tempfile::tempdir().unwrap();
    let imported = Operations::open(dest.path()).unwrap();
    imported
        .import_api_keys(serde_json::from_value(json!({"backup":backup})).unwrap())
        .unwrap();
    let restored = imported.authenticate_api_key(&key.secret).unwrap();
    assert!(restored.allows("model-a") && !restored.allows("model-b"));
    update(json!({"revision":2,"deniedModels":[]}));
    assert!(ops.revalidate_api_key(&open).is_err());
    assert!(
        ops.authenticate_api_key(&key.secret)
            .unwrap()
            .allows("model-b")
    );
}

#[test]
fn ordered_group_authorizations_are_persistent_revisioned_and_portable() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let ops = Operations::open(dir.path()).unwrap();
    let second = ops
        .save_group(
            None,
            GroupInput {
                revision: 1,
                name: "secondary".into(),
                enabled: true,
                models: None,
                denied_models: None,
            },
        )
        .unwrap();
    for ids in [
        vec![],
        vec![second, second],
        vec![DEFAULT_GROUP, Uuid::new_v4()],
    ] {
        assert!(
            ops.create_api_key(ApiKeyCreate {
                group_ids: ids,
                ..input(DEFAULT_GROUP)
            })
            .is_err()
        );
    }
    let created = ops
        .create_api_key(ApiKeyCreate {
            group_ids: vec![DEFAULT_GROUP, second],
            ..input(DEFAULT_GROUP)
        })
        .unwrap();
    assert_eq!(ops.delete_group(second, 2).unwrap_err().code, "BUSY");
    let prior = ops.authenticate_api_key(&created.secret).unwrap();
    let edit = ops
        .update_api_key(
            created.key.id,
            serde_json::from_value(json!({"revision":1,"groupIds":[second,DEFAULT_GROUP]}))
                .unwrap(),
        )
        .unwrap();
    assert_eq!(edit.group_ids, [second, DEFAULT_GROUP]);
    assert!(ops.revalidate_api_key(&prior).is_err());
    drop(ops);
    let ops = Operations::open(dir.path()).unwrap();
    assert_eq!(
        ops.list_api_keys().unwrap()[0].group_ids,
        [second, DEFAULT_GROUP]
    );
    let backup = ops.export_api_keys().unwrap();
    ops.delete_api_key(edit.id, edit.revision).unwrap();
    ops.import_api_keys(serde_json::from_value(json!({"backup":backup})).unwrap())
        .unwrap();
    assert_eq!(
        ops.authenticate_api_key(&created.secret).unwrap().group_id,
        second
    );
    ops.save_group(
        Some(second),
        GroupInput {
            revision: 2,
            name: "secondary".into(),
            enabled: false,
            models: None,
            denied_models: None,
        },
    )
    .unwrap();
    assert_eq!(
        ops.authenticate_api_key(&created.secret).unwrap().group_id,
        DEFAULT_GROUP
    );
}

#[test]
fn outdated_key_formats_are_rejected_without_repair() {
    let dir = tempfile::tempdir().unwrap();
    let ops = Operations::open(dir.path()).unwrap();
    let key = ops.create_api_key(input(DEFAULT_GROUP)).unwrap();
    drop(ops);
    let db = rusqlite::Connection::open(dir.path().join("operations.sqlite3")).unwrap();
    for (secret, prefix) in [
        (
            format!("cr_live_{}", "a".repeat(64)),
            "cr_live_aaaaaaaa…aaaa".to_string(),
        ),
        (key.secret, format!("{}…", &key.key.prefix[..11])),
    ] {
        db.execute(
            "UPDATE api_keys SET secret=?1,prefix=?2",
            [&secret, &prefix],
        )
        .unwrap();
        assert_eq!(
            Operations::open(dir.path()).err().unwrap().code,
            "DATABASE_SCHEMA"
        );
        let stored: (String, String) = db
            .query_row("SELECT secret,prefix FROM api_keys", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(stored, (secret, prefix));
    }
}

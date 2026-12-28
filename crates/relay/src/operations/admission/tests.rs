use super::*;
use crate::operations::StatsQuery;

#[tokio::test(start_paused = true)]
async fn only_relevant_waiters_wake_on_key_edits_and_capacity_changes() {
    use crate::operations::{AccountInput, ApiKeyUpdate, DEFAULT_GROUP};
    let dir = tempfile::tempdir().unwrap();
    let ops = Operations::open(dir.path()).unwrap();
    let id = Uuid::new_v4();
    ops.register_accounts(&[(id, "shared".into())]).unwrap();
    let revision = || ops.snapshot()["revision"].as_u64().unwrap();
    ops.set_account(
        id,
        AccountInput {
            revision: revision(),
            enabled: true,
            max_concurrency: 2,
            group_id: DEFAULT_GROUP,
        },
    )
    .unwrap();
    ops.set_global(revision(), 1).unwrap();
    let client = |name| {
        let key = ops
            .create_api_key(
                serde_json::from_value(serde_json::json!({"name":name,"groupIds":[DEFAULT_GROUP]}))
                    .unwrap(),
            )
            .unwrap();
        ops.authenticate_api_key(&key.secret).unwrap()
    };
    let a = client("a");
    let b = client("b");
    let active = ops.acquire_client(id, &b).await.unwrap();
    let queue = |access: &ClientAccess| {
        let Entry::Waiting(w) = ops
            .enter(
                Some(id),
                Some(DEFAULT_GROUP),
                "inference",
                "responses",
                (true, true, false),
                Some(access.clone()),
                None,
            )
            .unwrap()
        else {
            panic!("global capacity must be full")
        };
        w
    };
    let first = queue(&a);
    let second = queue(&b);
    let changed = ops.changed.notified();
    tokio::pin!(changed);
    assert!(futures_util::poll!(&mut changed).is_pending());
    ops.update_api_key(
        a.key_id,
        ApiKeyUpdate {
            revision: 1,
            name: Some("renamed".into()),
            ..Default::default()
        },
    )
    .unwrap();
    ops.set_retention(revision(), 7).unwrap();
    ops.set_request_body_limit(revision(), 64).unwrap();
    assert!(futures_util::poll!(&mut changed).is_pending());
    use futures_util::FutureExt;
    assert!(first.wake.notified().now_or_never().is_none());
    ops.update_api_key(
        a.key_id,
        ApiKeyUpdate {
            revision: 2,
            state: Some("paused".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(first.wake.notified().now_or_never().is_some());
    assert!(second.wake.notified().now_or_never().is_none());
    assert!(futures_util::poll!(&mut changed).is_pending());
    assert_eq!(first.wait().await.err().unwrap().code, "INVALID_API_KEY");
    ops.set_global(revision(), 2).unwrap();
    assert!(futures_util::poll!(&mut changed).is_ready());
    second.wait().await.unwrap().complete(Ok(())).unwrap();
    active.complete(Ok(())).unwrap();
    assert_eq!(ops.snapshot()["queued"], 0);
}

#[tokio::test(start_paused = true)]
async fn recovery_deadline_belongs_to_the_blocked_route_only() {
    use crate::operations::{AccountInput, DEFAULT_GROUP};
    let dir = tempfile::tempdir().unwrap();
    let ops = Operations::open(dir.path()).unwrap();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    ops.register_accounts(&[(a, "a".into()), (b, "b".into())])
        .unwrap();
    for account in [a, b] {
        ops.set_account(
            account,
            AccountInput {
                revision: ops.snapshot()["revision"].as_u64().unwrap(),
                enabled: true,
                max_concurrency: 1,
                group_id: DEFAULT_GROUP,
            },
        )
        .unwrap();
    }
    let key = ops
        .create_api_key(
            serde_json::from_value(
                serde_json::json!({"name":"recovery","groupIds":[DEFAULT_GROUP]}),
            )
            .unwrap(),
        )
        .unwrap();
    let access = ops.authenticate_api_key(&key.secret).unwrap();
    let active = ops.acquire_client(b, &access).await.unwrap();
    for _ in 0..3 {
        ops.record_native_health(a, &Err(Error::new("RPC_TIMEOUT", "fixture")));
    }
    let select = |id| {
        Operations::select(
            &ops.inner.lock().unwrap(),
            Some(id),
            Some(DEFAULT_GROUP),
            true,
            Some(&access),
            None,
            Slot::Shared,
        )
        .unwrap()
    };
    let until = tokio::time::Instant::now() + Duration::from_secs(30);
    assert_eq!(select(a).recovery_at, Some(until));
    let other = select(b);
    assert!(other.rejection.is_some());
    assert_eq!(other.recovery_at, None);
    tokio::time::advance(Duration::from_secs(30)).await;
    let recovered = select(a);
    assert_eq!(recovered.recovery_at, None);
    assert!(recovered.rejection.is_none());
    active.complete(Ok(())).unwrap();
}

#[tokio::test(start_paused = true)]
async fn test_chat_bypasses_full_capacity_and_still_excludes_maintenance() {
    use crate::operations::{AccountInput, DEFAULT_GROUP};
    let dir = tempfile::tempdir().unwrap();
    let ops = Operations::open(dir.path()).unwrap();
    let id = Uuid::new_v4();
    ops.register_accounts(&[(id, "shared".into())]).unwrap();
    let revision = || ops.snapshot()["revision"].as_u64().unwrap();
    ops.set_account(
        id,
        AccountInput {
            revision: revision(),
            enabled: true,
            max_concurrency: 1,
            group_id: DEFAULT_GROUP,
        },
    )
    .unwrap();
    ops.set_global(revision(), 1).unwrap();
    let key = ops
        .create_api_key(
            serde_json::from_value(serde_json::json!({"name":"client","groupIds":[DEFAULT_GROUP]}))
                .unwrap(),
        )
        .unwrap();
    let access = ops.authenticate_api_key(&key.secret).unwrap();
    let chat = || ops.acquire(Some(id), None, "diagnostic", "chat_test");
    let client = ops.acquire_client(id, &access).await.unwrap();
    let mut waiting = Box::pin(ops.acquire_client(id, &access));
    assert!(futures_util::poll!(&mut waiting).is_pending());
    let first = chat().await.unwrap();
    let second = chat().await.unwrap();
    assert_eq!(ops.snapshot()["active"], 1);
    assert_eq!(ops.snapshot()["queued"], 1);
    client.complete(Ok(())).unwrap();
    waiting.await.unwrap().complete(Ok(())).unwrap();
    assert_eq!(ops.snapshot()["active"], 0);
    assert!(ops.require_account_idle(id).is_err());
    let mut check = Box::pin(ops.acquire(Some(id), None, "diagnostic", "verify_feature"));
    assert!(futures_util::poll!(&mut check).is_pending());
    first.complete(Ok(())).unwrap();
    assert!(futures_util::poll!(&mut check).is_pending());
    drop(second);
    let exclusive = check.await.unwrap();
    let mut cancelled = Box::pin(chat());
    assert!(futures_util::poll!(&mut cancelled).is_pending());
    drop(cancelled);
    assert_eq!(ops.snapshot()["queued"], 0);
    let mut queued = Box::pin(chat());
    assert!(futures_util::poll!(&mut queued).is_pending());
    exclusive.complete(Ok(())).unwrap();
    let resumed = queued.await.unwrap();
    assert_eq!(ops.snapshot()["active"], 0);
    ops.acquire_client(id, &access)
        .await
        .unwrap()
        .complete(Ok(()))
        .unwrap();
    resumed.complete(Ok(())).unwrap();
    ops.require_account_idle(id).unwrap();
}

#[tokio::test(start_paused = true)]
async fn test_chat_resumes_after_maintenance_even_when_global_capacity_is_full() {
    let dir = tempfile::tempdir().unwrap();
    let ops = Operations::open(dir.path()).unwrap();
    let id = Uuid::new_v4();
    ops.register_accounts(&[(id, "chat".into())]).unwrap();
    let revision = || ops.snapshot()["revision"].as_u64().unwrap();
    ops.set_global(revision(), 2).unwrap();
    let other = ops.begin(None, None, "diagnostic", "check", true).unwrap();
    let maintenance = ops
        .begin_account_maintenance(id, "management", "restart")
        .unwrap();
    let mut waiting = Box::pin(ops.acquire(Some(id), None, "diagnostic", "chat_test"));
    assert!(futures_util::poll!(&mut waiting).is_pending());
    ops.set_global(revision(), 1).unwrap();
    maintenance.complete(Ok(())).unwrap();
    waiting.await.unwrap().complete(Ok(())).unwrap();
    ops.set_account_activation(id, revision(), false, None)
        .unwrap();
    let paused = ops
        .begin_account_maintenance(id, "diagnostic", "chat_test")
        .unwrap();
    assert_eq!(ops.snapshot()["active"], 1);
    other.complete(Ok(())).unwrap();
    ops.set_account(
        id,
        crate::operations::AccountInput {
            revision: revision(),
            group_id: crate::operations::DEFAULT_GROUP,
            enabled: true,
            max_concurrency: 1,
        },
    )
    .unwrap();
    assert_eq!(
        ops.begin(Some(id), None, "diagnostic", "chat_test", true)
            .err()
            .unwrap()
            .code,
        "CONCURRENCY_LIMIT"
    );
    paused.complete(Ok(())).unwrap();
    assert_eq!(ops.snapshot()["active"], 0);
}

#[test]
fn independent_quota_refresh_preserves_running_inference() {
    let temp = tempfile::tempdir().unwrap();
    let ops = Operations::open(temp.path()).unwrap();
    let account = Uuid::new_v4();
    ops.register_accounts(&[(account, "busy account".into())])
        .unwrap();
    let inference = ops
        .begin(Some(account), None, "inference", "responses", true)
        .unwrap();
    for outcome in ["success", "failure", "cancelled"] {
        let refresh = ops
            .begin(Some(account), None, "management", "quota_refresh", false)
            .unwrap();
        assert_eq!(ops.snapshot()["active"], 1);
        assert_eq!(ops.clear_request_history().unwrap(), 0);
        match outcome {
            "success" => refresh.complete(Ok(())).unwrap(),
            "failure" => assert_eq!(
                refresh
                    .complete::<()>(Err(Error::new("RPC_TIMEOUT", "timeout")))
                    .unwrap_err()
                    .code,
                "RPC_TIMEOUT"
            ),
            _ => drop(refresh),
        }
        assert_eq!(ops.snapshot()["active"], 1);
    }
    inference.complete(Ok(())).unwrap();
    assert_eq!(ops.snapshot()["active"], 0);
    assert_eq!(
        ops.statistics(StatsQuery::default()).unwrap()["summary"]["total"],
        1
    );
}

#[test]
fn subscription_reads_share_busy_accounts_and_release_only_their_own_lease() {
    for outcome in ["success", "failure", "cancelled"] {
        let temp = tempfile::tempdir().unwrap();
        let ops = Operations::open(temp.path()).unwrap();
        let account = Uuid::new_v4();
        ops.register_accounts(&[(account, "busy subscription account".into())])
            .unwrap();
        ops.inner
            .lock()
            .unwrap()
            .settings
            .accounts
            .iter_mut()
            .find(|a| a.id == account)
            .unwrap()
            .max_concurrency = 1;
        let inference = ops
            .begin(Some(account), None, "inference", "responses", true)
            .unwrap();
        let refresh = ops
            .begin(
                Some(account),
                None,
                "management",
                "subscription_refresh",
                false,
            )
            .unwrap();
        assert_eq!(ops.snapshot()["active"], 1);
        assert_eq!(ops.inner.lock().unwrap().active.len(), 2);

        inference.complete(Ok(())).unwrap();
        // A new inference can start while the independent query is still running.
        let next = ops
            .begin(Some(account), None, "inference", "responses", true)
            .unwrap();
        match outcome {
            "success" => refresh.complete(Ok(())).unwrap(),
            "failure" => assert_eq!(
                refresh
                    .complete::<()>(Err(Error::new("RPC_TIMEOUT", "timeout")))
                    .unwrap_err()
                    .code,
                "RPC_TIMEOUT"
            ),
            _ => drop(refresh),
        }
        assert_eq!(ops.snapshot()["active"], 1);
        assert_eq!(ops.inner.lock().unwrap().active.len(), 1);
        assert_eq!(ops.clear_request_history().unwrap(), 2);
        next.complete(Ok(())).unwrap();
        assert!(ops.inner.lock().unwrap().active.is_empty());
        assert_eq!(ops.snapshot()["storageHealthy"], true);

        ops.start_shutdown().unwrap();
        assert_eq!(
            ops.begin(
                Some(account),
                None,
                "management",
                "subscription_refresh",
                false
            )
            .err()
            .unwrap()
            .code,
            "SERVICE_DRAINING"
        );
    }
}

#[test]
fn quota_refresh_reserves_capacity_without_request_history() {
    let temp = tempfile::tempdir().unwrap();
    let ops = Operations::open(temp.path()).unwrap();
    let account = Uuid::new_v4();
    ops.register_accounts(&[(account, "account".into())])
        .unwrap();

    for outcome in ["success", "failure", "cancelled"] {
        let lease = ops
            .begin_account_maintenance(account, "management", "quota_refresh")
            .unwrap();
        assert_eq!(ops.snapshot()["active"], 1);
        assert_eq!(
            ops.statistics(StatsQuery::default()).unwrap()["summary"]["total"],
            0
        );
        assert_eq!(ops.clear_request_history().unwrap(), 0);
        assert_eq!(
            ops.begin_account_maintenance(account, "management", "quota_refresh")
                .err()
                .unwrap()
                .code,
            "CONCURRENCY_LIMIT"
        );
        match outcome {
            "success" => lease.complete(Ok(())).unwrap(),
            "failure" => assert_eq!(
                lease
                    .complete::<()>(Err(Error::new("QUOTA_UNSUPPORTED", "unsupported")))
                    .unwrap_err()
                    .code,
                "QUOTA_UNSUPPORTED"
            ),
            _ => drop(lease),
        }
        assert_eq!(ops.snapshot()["active"], 0);
        assert_eq!(ops.snapshot()["storageHealthy"], true);
        assert_eq!(ops.clear_request_history().unwrap(), 0);
    }

    for (kind, action) in [
        ("management", "quota_reset"),
        ("diagnostic", "verify_feature"),
        ("inference", "responses"),
    ] {
        ops.begin(Some(account), None, kind, action, true)
            .unwrap()
            .complete(Ok(()))
            .unwrap();
    }
    assert_eq!(
        ops.statistics(StatsQuery::default()).unwrap()["summary"]["total"],
        3
    );
}

#[test]
fn unjournaled_maintenance_settles_under_an_external_write_lock() {
    let dir = tempfile::tempdir().unwrap();
    let ops = Operations::open(dir.path()).unwrap();
    let account = Uuid::new_v4();
    ops.register_accounts(&[(account, "native".into())])
        .unwrap();
    let writer = rusqlite::Connection::open(dir.path().join("operations.sqlite3")).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();

    for action in ["auto_start", "quota_refresh"] {
        for outcome in ["success", "failure", "cancel", "drop"] {
            let lease = if action == "auto_start" {
                ops.begin_account_maintenance(account, "management", action)
            } else {
                ops.begin(Some(account), None, "management", action, false)
            }
            .unwrap();
            assert_eq!(ops.inner.lock().unwrap().active.len(), 1);
            match outcome {
                "success" => lease.complete(Ok(())).unwrap(),
                "drop" => drop(lease),
                _ => {
                    let code = if outcome == "cancel" {
                        "REQUEST_CANCELLED"
                    } else {
                        "RPC_TIMEOUT"
                    };
                    assert_eq!(
                        lease
                            .complete::<()>(Err(Error::new(code, "fixture")))
                            .unwrap_err()
                            .code,
                        code
                    );
                }
            }
            assert!(ops.inner.lock().unwrap().active.is_empty());
            assert_eq!(ops.snapshot()["storageHealthy"], true);
        }
    }

    writer.execute_batch("ROLLBACK").unwrap();
    assert_eq!(
        ops.statistics(StatsQuery::default()).unwrap()["summary"]["total"],
        0
    );
    ops.begin(Some(account), None, "inference", "responses", true)
        .unwrap()
        .complete(Ok(()))
        .unwrap();
    assert_eq!(
        ops.statistics(StatsQuery::default()).unwrap()["summary"]["total"],
        1
    );
}

#[test]
fn journaled_settlement_still_reports_storage_failure_and_releases_capacity() {
    let dir = tempfile::tempdir().unwrap();
    let ops = Operations::open(dir.path()).unwrap();
    let lease = ops.begin(None, None, "diagnostic", "check", true).unwrap();
    let writer = rusqlite::Connection::open(dir.path().join("operations.sqlite3")).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    ops.inner
        .lock()
        .unwrap()
        .db
        .busy_timeout(std::time::Duration::ZERO)
        .unwrap();
    assert_eq!(
        lease.complete(Ok(())).unwrap_err().code,
        "OPERATIONS_STORAGE"
    );
    assert_eq!(ops.snapshot()["active"], 0);
    assert_eq!(ops.snapshot()["storageHealthy"], false);
    writer.execute_batch("ROLLBACK").unwrap();
    assert_eq!(
        ops.begin(None, None, "diagnostic", "next", true)
            .err()
            .unwrap()
            .code,
        "OPERATIONS_STORAGE"
    );
}

#[tokio::test]
async fn startup_release_wakes_a_queued_request_and_preserves_its_journal() {
    let dir = tempfile::tempdir().unwrap();
    let ops = Operations::open(dir.path()).unwrap();
    let account = Uuid::new_v4();
    ops.register_accounts(&[(account, "native".into())])
        .unwrap();
    let startup = ops
        .begin_account_maintenance(account, "management", "auto_start")
        .unwrap();
    // A waiting caller has a journal row even when its action name matches startup.
    let mut waiting = Box::pin(ops.acquire(Some(account), None, "management", "auto_start"));
    assert!(futures_util::poll!(&mut waiting).is_pending());
    assert_eq!(ops.snapshot()["queued"], 1);
    drop(startup);
    let queued = waiting.await.unwrap();
    assert_eq!(ops.snapshot()["queued"], 0);
    let result = queued.complete::<()>(Err(Error::new("RPC_TIMEOUT", "fixture")));
    assert_eq!(result.unwrap_err().code, "RPC_TIMEOUT");
    let stats = ops.statistics(StatsQuery::default()).unwrap();
    assert_eq!(stats["summary"]["total"], 1);
    assert_eq!(stats["records"][0]["status"], "failed");
    assert_eq!(stats["records"][0]["errorCode"], "RPC_TIMEOUT");
    assert_eq!(ops.snapshot()["active"], 0);
}

#[test]
fn reopening_preserves_current_history_and_recovers_interrupted_work() {
    let temp = tempfile::tempdir().unwrap();
    let ops = Operations::open(temp.path()).unwrap();
    for (id, status) in [
        ("success", "succeeded"),
        ("failed", "failed"),
        ("running", "running"),
    ] {
        ops.inner.lock().unwrap().db.execute("INSERT INTO requests(id,started_at,kind,action,status) VALUES(?1,?2,'inference','responses',?3)",params![id,crate::now_ms() as i64,status]).unwrap();
    }
    drop(ops);
    let ops = Operations::open(temp.path()).unwrap();
    let stats = ops.statistics(StatsQuery::default()).unwrap();
    assert_eq!(stats["summary"]["total"], 3);
    assert!(
        stats["records"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == "running" && r["status"] == "interrupted")
    );
    assert_eq!(ops.clear_request_history().unwrap(), 3);
}

#[tokio::test]
async fn queued_bytes_follow_pending_entries_on_cancel_drop_dispatch_and_shutdown() {
    use crate::operations::{ApiKeyCreate, DEFAULT_GROUP};
    let dir = tempfile::tempdir().unwrap();
    let ops = Operations::open(dir.path()).unwrap();
    let account = Uuid::new_v4();
    ops.register_accounts(&[(account, "limited".into())])
        .unwrap();
    let revision = || ops.snapshot()["revision"].as_u64().unwrap();
    ops.set_inference_route(account,revision(),Some(serde_json::from_value(serde_json::json!({"id":"test","model":"m","baseUrl":"http://127.0.0.1:9/v1","auth":"none","forwardHeaders":[],"requiredHeaders":[],"mcpServers":[]})).unwrap())).unwrap();
    ops.set_global(revision(), 1).unwrap();
    let key = ops
        .create_api_key(ApiKeyCreate {
            denied_models: vec![],
            fast_mode: false,
            name: "test".into(),
            group_ids: vec![DEFAULT_GROUP],
            models: vec![],
            expires_in_days: None,
            max_concurrency: 0,
        })
        .unwrap();
    let access = ops.authenticate_api_key(&key.secret).unwrap();
    let submit = |id, bytes| {
        ops.acquire_sized(
            &access,
            RoutingRequest {
                id,
                model: "m".into(),
                ..Default::default()
            },
            None,
            bytes,
        )
    };
    let held = submit(Uuid::new_v4(), 1).await.unwrap();
    let id = Uuid::new_v4();
    let mut pending = Box::pin(submit(id, QUEUE_BYTE_LIMIT));
    assert!(futures_util::poll!(&mut pending).is_pending());
    assert_eq!(
        submit(Uuid::new_v4(), 1).await.err().unwrap().code,
        "QUEUE_FULL"
    );
    ops.cancel_queued(id).unwrap();
    assert_eq!(pending.await.err().unwrap().code, "REQUEST_CANCELLED");
    let mut dropped = Box::pin(submit(Uuid::new_v4(), QUEUE_BYTE_LIMIT));
    assert!(futures_util::poll!(&mut dropped).is_pending());
    drop(dropped);
    let mut next = Box::pin(submit(Uuid::new_v4(), QUEUE_BYTE_LIMIT));
    assert!(futures_util::poll!(&mut next).is_pending());
    held.complete(Ok(())).unwrap();
    let active = next.await.unwrap();
    let mut last = Box::pin(submit(Uuid::new_v4(), QUEUE_BYTE_LIMIT));
    assert!(futures_util::poll!(&mut last).is_pending());
    ops.start_shutdown().unwrap();
    assert_eq!(last.await.err().unwrap().code, "SERVICE_SHUTDOWN");
    active.complete(Ok(())).unwrap();
    assert_eq!(ops.snapshot()["queued"], 0);
}

#[tokio::test]
async fn saturated_feature_route_does_not_hide_a_later_eligible_waiter() {
    use crate::operations::{ApiKeyCreate, DEFAULT_GROUP};
    let dir = tempfile::tempdir().unwrap();
    let ops = Operations::open(dir.path()).unwrap();
    let search = Uuid::new_v4();
    let text = Uuid::new_v4();
    ops.register_accounts(&[(search, "search".into()), (text, "text".into())])
        .unwrap();
    let revision = || ops.snapshot()["revision"].as_u64().unwrap();
    for account in [search, text] {
        let route = serde_json::from_value(serde_json::json!({
            "id":"test","model":"m","baseUrl":"http://127.0.0.1:9/v1","auth":"none",
            "forwardHeaders":[],"requiredHeaders":[],"mcpServers":[]
        }))
        .unwrap();
        ops.set_inference_route(account, revision(), Some(route))
            .unwrap();
    }
    ops.set_disabled_features(text, revision(), vec![Feature::WebSearch])
        .unwrap();
    let key = ops
        .create_api_key(ApiKeyCreate {
            denied_models: vec![],
            fast_mode: false,
            name: "test".into(),
            group_ids: vec![DEFAULT_GROUP],
            models: vec![],
            expires_in_days: None,
            max_concurrency: 0,
        })
        .unwrap();
    let access = ops.authenticate_api_key(&key.secret).unwrap();
    let hold = |account| {
        ops.begin(Some(account), None, "management", "check", true)
            .unwrap()
    };
    let busy = hold(search);
    let other = hold(text);
    let submit = |id, features| {
        ops.acquire_inference(
            &access,
            RoutingRequest {
                id,
                model: "m".into(),
                features,
                ..Default::default()
            },
        )
    };
    let first = Uuid::new_v4();
    let last = Uuid::new_v4();
    let mut a = Box::pin(submit(first, vec![Feature::WebSearch]));
    let mut b = Box::pin(submit(Uuid::new_v4(), vec![Feature::WebSearch]));
    let mut c = Box::pin(submit(last, vec![]));
    assert!(futures_util::poll!(&mut a).is_pending());
    assert!(futures_util::poll!(&mut b).is_pending());
    assert!(futures_util::poll!(&mut c).is_pending());
    other.complete(Ok(())).unwrap();
    assert_eq!(
        Operations::first_eligible(&ops.inner.lock().unwrap()),
        Some(last)
    );
    let lease = c.await.unwrap();
    assert_eq!(lease.account_id, Some(text));
    busy.complete(Ok(())).unwrap();
    assert_eq!(
        Operations::first_eligible(&ops.inner.lock().unwrap()),
        Some(first)
    );
    assert!(futures_util::poll!(&mut b).is_pending());
    assert_eq!(a.await.unwrap().account_id, Some(search));
    assert_eq!(b.await.unwrap().account_id, Some(search));
    lease.complete(Ok(())).unwrap();
    assert_eq!(ops.snapshot()["queued"], 0);
}

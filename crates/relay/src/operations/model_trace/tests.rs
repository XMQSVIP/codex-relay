use super::*;
use crate::operations::{DEFAULT_GROUP, GroupInput};

fn fixture() -> (tempfile::TempDir, Arc<Operations>, Uuid) {
    let dir = tempfile::tempdir().unwrap();
    let ops = Operations::open(dir.path()).unwrap();
    let id = Uuid::new_v4();
    ops.register_accounts(&[(id, "probe".into())]).unwrap();
    let route=serde_json::from_value(json!({"id":"fixture","model":"gpt-5.4","baseUrl":"http://127.0.0.1:9/v1","auth":"none","forwardHeaders":[],"requiredHeaders":[],"mcpServers":[]})).unwrap();
    ops.set_inference_route(id, revision(&ops), Some(route))
        .unwrap();
    ops.trace_account_ready(id, false);
    (dir, ops, id)
}
fn revision(ops: &Operations) -> u64 {
    ops.snapshot()["revision"].as_u64().unwrap()
}
fn disabled() -> Schedule {
    Schedule {
        enabled: false,
        ..Default::default()
    }
}
fn verdict(accepted: Option<&str>) -> Score {
    Score {
        accepted: accepted.map(str::to_owned),
        probability: 0.97,
        target_probability: 0.02,
        unknown_probability: 0.01,
        valid: 3,
    }
}

#[test]
fn cancelling_a_due_probe_defers_the_next_scan_but_allows_manual_checks() {
    let (_dir, ops, id) = fixture();
    let model = Schedule::default().model;
    let start = |automatic| {
        ops.trace_start(id, model.clone(), automatic, CancellationToken::new())
            .unwrap()
    };
    let run = start(true);
    let lease = run.lease(1).unwrap();
    ops.cancel_trace(id).unwrap();
    assert!(run.cancel.is_cancelled());
    drop(lease);
    run.finish(Ok(verdict(None))).unwrap();
    drop(run);
    ops.trace_account_ready(id, false);
    assert!(ops.trace_due().is_empty());
    assert_eq!(ops.snapshot()["active"], 0);
    assert!(ops.snapshot()["accounts"][0]["modelTrace"]["report"].is_null());

    let manual = start(false);
    manual.lease(1).unwrap().complete(Ok(())).unwrap();
    manual.finish(Ok(verdict(Some("other")))).unwrap();
    drop(manual);
    let report = ops.snapshot()["accounts"][0]["modelTrace"]["report"].clone();
    assert_eq!(report["warnings"].as_array().unwrap().len(), 1);
    ops.inner
        .lock()
        .unwrap()
        .runtime
        .model_trace
        .reports
        .get_mut(&id)
        .unwrap()
        .checked
        .insert(model.clone(), now_ms() - 86_400_000);
    let expired = start(true);
    expired.lease(1).unwrap().complete(Ok(())).unwrap();
    ops.cancel_trace(id).unwrap();
    drop(expired);
    assert!(ops.trace_due().is_empty());
    assert_eq!(
        ops.snapshot()["accounts"][0]["modelTrace"]["report"],
        report
    );
    ops.inner
        .lock()
        .unwrap()
        .runtime
        .model_trace
        .startup
        .insert(id, Startup::Deferred(now_ms() - 3_600_000));
    assert!(ops.trace_due().is_empty());
    ops.set_model_trace(
        revision(&ops),
        Schedule {
            interval_hours: 1,
            ..Default::default()
        },
        true,
    )
    .unwrap();
    assert_eq!(ops.trace_due(), vec![(id, model.clone())]);
    let manual = start(false);
    manual.lease(1).unwrap().complete(Ok(())).unwrap();
    ops.cancel_trace(id).unwrap();
    drop(manual);
    assert!(ops.trace_due().is_empty());
    ops.trace_account_ready(id, true);
    assert_eq!(ops.trace_due(), vec![(id, model)]);
}

#[test]
fn automatic_scan_obeys_policy_and_releases_reservations() {
    let (_dir, ops, id) = fixture();
    let model = Schedule::default().model;
    assert_eq!(ops.trace_due(), vec![(id, model.clone())]);
    let base = revision(&ops);
    for bad in [
        Schedule {
            interval_hours: 0,
            ..Schedule::default()
        },
        Schedule {
            interval_hours: 721,
            ..Schedule::default()
        },
        Schedule {
            reasoning_effort: Some("unknown".into()),
            ..Schedule::default()
        },
        Schedule {
            model: "unknown".into(),
            ..Schedule::default()
        },
    ] {
        assert_eq!(
            ops.set_model_trace(base, bad, true).unwrap_err().code,
            "INVALID_INPUT"
        );
    }
    ops.set_model_trace(base, Schedule::default(), true)
        .unwrap();
    assert_eq!(
        ops.set_model_trace(base, Schedule::default(), true)
            .unwrap_err()
            .code,
        "CONFIG_CONFLICT"
    );
    let busy = ops
        .begin(Some(id), None, "diagnostic", "other", true)
        .unwrap();
    assert!(ops.trace_due().is_empty());
    drop(busy);
    assert_eq!(ops.trace_due(), vec![(id, model.clone())]);
    let reserve = || ops.trace_start(id, model.clone(), true, CancellationToken::new());
    let job = reserve().unwrap();
    assert!(ops.trace_due().is_empty());
    assert_eq!(reserve().err().unwrap().code, "BUSY");
    let lease = job.lease(1).unwrap();
    assert_eq!(ops.snapshot()["active"], 0);
    assert!(ops.require_account_idle(id).is_err());
    ops.set_model_trace(revision(&ops), disabled(), true)
        .unwrap();
    assert!(job.cancel.is_cancelled());
    drop(lease);
    drop(job);
    assert_eq!(ops.snapshot()["active"], 0);
    ops.set_model_trace(revision(&ops), Schedule::default(), true)
        .unwrap();
    let job = reserve().unwrap();
    ops.save_group(
        Some(DEFAULT_GROUP),
        GroupInput {
            revision: revision(&ops),
            name: "group".into(),
            enabled: true,
            models: None,
            denied_models: Some(vec![model.clone()]),
        },
    )
    .unwrap();
    assert!(job.cancel.is_cancelled());
    assert!(job.lease(2).is_err());
    drop(job);
    assert!(ops.trace_due().is_empty());
    assert!(
        ops.trace_start(id, model, false, CancellationToken::new())
            .is_err()
    );
}

#[test]
fn console_warning_tracks_enabled_accounts_across_views() {
    use crate::operations::ConsoleView;

    let (_dir, ops, id) = fixture();
    let other = Uuid::new_v4();
    ops.register_accounts(&[(other, "other".into())]).unwrap();
    let assert_warning = |expected: bool| {
        for (view, selected) in [
            (ConsoleView::Accounts, None),
            (ConsoleView::Accounts, Some(other)),
            (ConsoleView::Security, None),
        ] {
            assert_eq!(
                ops.console_snapshot(view, selected)["hasEnabledDegradedAccount"],
                expected
            );
        }
    };
    let model = Schedule::default().model;
    let check = |accepted: &str| {
        ops.trace_start(id, model.clone(), false, CancellationToken::new())
            .unwrap()
            .finish(Ok(verdict(Some(accepted))))
            .unwrap();
    };
    assert_warning(false);
    check("gpt-5.4");
    assert_warning(true);
    ops.set_account_activation(id, revision(&ops), false, None)
        .unwrap();
    assert_warning(false);
    ops.set_account_activation(id, revision(&ops), true, None)
        .unwrap();
    assert_warning(true);
    check(&model);
    assert_warning(false);
}

#[test]
fn warning_survives_restart_and_inconclusive_checks_until_same_target_matches() {
    let (dir, ops, id) = fixture();
    let model = Schedule::default().model;
    ops.set_model_trace(revision(&ops), Schedule::default(), true)
        .unwrap();
    let before = revision(&ops);
    let job = ops
        .trace_start(id, model.clone(), true, CancellationToken::new())
        .unwrap();
    job.lease(1).unwrap().complete(Ok(())).unwrap();
    job.finish(Ok(verdict(Some("gpt-5.4")))).unwrap();
    drop(job);
    assert_eq!(revision(&ops), before);
    assert!(ops.trace_due().is_empty());
    drop(ops);
    let ops = Operations::open(dir.path()).unwrap();
    let warnings = || ops.snapshot()["accounts"][0]["modelTrace"]["report"]["warnings"].clone();
    let access = caller(&ops, 0);
    ops.inner.lock().unwrap().settings.model_trace_skip_degraded = true;
    let request = crate::operations::RoutingRequest {
        id: Uuid::new_v4(),
        model: model.clone(),
        ..Default::default()
    };
    let selected = {
        let inner = ops.inner.lock().unwrap();
        Operations::select(
            &inner,
            None,
            Some(DEFAULT_GROUP),
            true,
            Some(&access),
            Some(&request),
            super::super::admission::Slot::Shared,
        )
        .unwrap()
    };
    assert_eq!(selected.rejection.unwrap().code, "INFERENCE_DISABLED");
    let check = |target: &str, result| {
        ops.trace_start(id, target.into(), false, CancellationToken::new())
            .unwrap()
            .finish(result)
            .unwrap()
    };
    assert_eq!(warnings()[0]["model"], model);
    assert_eq!(ops.inference_route(DEFAULT_GROUP, &model).unwrap().0, id);
    check(&model, Err(Error::new("UPSTREAM_TIMEOUT", "timeout")));
    check(&model, Ok(verdict(None)));
    check("gpt-5.4", Ok(verdict(Some("gpt-5.4"))));
    assert!(ops.trace_due().is_empty());
    assert_eq!(warnings()[0]["model"], model);
    check(&model, Ok(verdict(Some(&model))));
    assert_eq!(warnings(), json!([]));
    check(&model, Ok(verdict(Some("gpt-5.4"))));
    ops.set_inference_route(id, revision(&ops), None).unwrap();
    assert!(ops.snapshot()["accounts"][0]["modelTrace"]["report"].is_null());
    assert!(ops.trace_due().is_empty());
}

#[tokio::test]
async fn a_bound_warning_continues_when_no_other_account_exists() {
    let (_dir, ops, id) = fixture();
    let model = Schedule::default().model;
    ops.inner.lock().unwrap().settings.model_trace_skip_degraded = true;
    let job = ops
        .trace_start(id, model.clone(), false, CancellationToken::new())
        .unwrap();
    job.lease(1).unwrap().complete(Ok(())).unwrap();
    job.finish(Ok(verdict(Some("another-model")))).unwrap();

    let access = caller(&ops, 0);
    let lease = ops
        .acquire_inference_on(
            &access,
            crate::operations::RoutingRequest {
                id: Uuid::new_v4(),
                model,
                ..Default::default()
            },
            Some(id),
        )
        .await
        .unwrap();
    assert_eq!(lease.account_id, Some(id));
    lease.complete(Ok(())).unwrap();
}

fn routing_pair() -> (tempfile::TempDir, Arc<Operations>, Uuid, Uuid) {
    let (dir, ops, a) = fixture();
    let b = Uuid::new_v4();
    ops.register_accounts(&[(b, "other".into())]).unwrap();
    ops.set_inference_route(b, revision(&ops), ops.configured_provider(a))
        .unwrap();
    ops.inner.lock().unwrap().settings.model_trace_skip_degraded = true;
    (dir, ops, a, b)
}

fn warn(ops: &Arc<Operations>, account: Uuid) {
    ops.trace_start(
        account,
        Schedule::default().model,
        false,
        CancellationToken::new(),
    )
    .unwrap()
    .finish(Ok(verdict(Some("another-model"))))
    .unwrap();
}

fn request() -> crate::operations::RoutingRequest {
    crate::operations::RoutingRequest {
        id: Uuid::new_v4(),
        model: Schedule::default().model,
        ..Default::default()
    }
}

#[tokio::test(start_paused = true)]
async fn bound_warning_is_enforced_before_and_during_a_key_wait() {
    let (_dir, ops, a, b) = routing_pair();
    let access = caller(&ops, 1);
    let held = ops.acquire_client(b, &access).await.unwrap();
    let mut queued = Box::pin(ops.acquire_inference_on(&access, request(), Some(a)));
    assert!(futures_util::poll!(&mut queued).is_pending());
    let started = tokio::time::Instant::now();
    warn(&ops, a);
    // Both paths must reject without waiting for the key or changing the binding.
    let fresh = ops.acquire_inference_on(&access, request(), Some(a));
    for result in [queued.await, fresh.await] {
        assert_eq!(result.err().unwrap().code, "INFERENCE_DISABLED");
    }
    assert!(
        started.elapsed().is_zero(),
        "must wake on the warning change"
    );
    assert_eq!(ops.snapshot()["active"], 1);
    assert_eq!(ops.snapshot()["queued"], 0);
    held.complete(Ok(())).unwrap();
    let next = ops.acquire_inference(&access, request()).await.unwrap();
    assert_eq!(next.account_id, Some(b));
    next.complete(Ok(())).unwrap();
}

#[tokio::test(start_paused = true)]
async fn skipped_warning_does_not_mask_cooldown_of_the_only_eligible_account() {
    let (_dir, ops, a, b) = routing_pair();
    let access = caller(&ops, 0);
    ops.set_queue(revision(&ops), 5, 1).unwrap();
    warn(&ops, a);
    let lease = ops.acquire_inference(&access, request()).await.unwrap();
    assert_eq!(lease.account_id, Some(b));
    lease
        .complete::<()>(Err(Error::new("UPSTREAM_RATE_LIMITED", "limited")))
        .unwrap_err();
    let error = ops
        .acquire_inference(&access, request())
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, "ACCOUNT_COOLDOWN");
    assert_eq!(error.retry_seconds(), Some(30));
    assert_eq!(ops.snapshot()["queued"], 0);
    assert_eq!(ops.snapshot()["active"], 0);
}

use crate::model_trace::{
    BUILTIN,
    update::{self, Outcome},
};

#[test]
fn update_pins_running_version_survives_restart_and_can_restore_offline() {
    let (dir, ops, id) = fixture();
    let base = revision(&ops);
    let job = ops
        .trace_start(
            id,
            Schedule::default().model,
            false,
            CancellationToken::new(),
        )
        .unwrap();
    let update = ops.begin_trace_update(None, true).unwrap().unwrap();
    assert_eq!(ops.snapshot()["modelTrace"]["updating"], "update");
    assert_eq!(
        ops.begin_trace_update(Some(base), false)
            .err()
            .unwrap()
            .code,
        "BUSY"
    );
    assert_eq!(ops.restore_trace(base).unwrap_err().code, "BUSY");
    update
        .finish(Ok(Outcome::Install(update::fixture())))
        .unwrap();
    drop(update);
    assert_eq!(job.bundle.revision(), BUILTIN.revision());
    assert_eq!(
        ops.snapshot()["accounts"][0]["modelTrace"]["running"]["revision"],
        BUILTIN.revision()
    );
    job.finish(Ok(verdict(None))).unwrap();
    drop(job);
    assert_eq!(ops.snapshot()["modelTrace"]["revision"], "b".repeat(40));
    assert!(ops.begin_trace_update(None, true).unwrap().is_none());
    assert_eq!(revision(&ops), base);
    drop(ops);
    let ops = Operations::open(dir.path()).unwrap();
    assert!(ops.begin_trace_update(None, true).unwrap().is_none());
    assert_eq!(
        ops.snapshot()["accounts"][0]["modelTrace"]["report"]["latest"]["revision"],
        BUILTIN.revision()
    );
    let job = ops
        .trace_start(
            id,
            Schedule::default().model,
            false,
            CancellationToken::new(),
        )
        .unwrap();
    assert_eq!(job.bundle.revision(), "b".repeat(40));
    ops.restore_trace(base).unwrap();
    assert_eq!(job.bundle.revision(), "b".repeat(40));
    assert!(!job.cancel.is_cancelled());
    drop(job);
    drop(ops);
    let ops = Operations::open(dir.path()).unwrap();
    assert_eq!(ops.snapshot()["modelTrace"]["builtin"], true);
    assert_eq!(ops.snapshot()["modelTrace"]["autoUpdate"], false);
    assert!(ops.begin_trace_update(None, true).unwrap().is_none());
    assert_eq!(
        ops.begin_trace_update(Some(base), false)
            .err()
            .unwrap()
            .code,
        "CONFIG_CONFLICT"
    );
}

#[test]
fn update_disable_check_failure_and_corrupt_cache_do_not_replay_probes() {
    let (dir, ops, id) = fixture();
    ops.set_model_trace(revision(&ops), Schedule::default(), true)
        .unwrap();
    let job = ops
        .trace_start(
            id,
            Schedule::default().model,
            true,
            CancellationToken::new(),
        )
        .unwrap();
    let automatic = ops.begin_trace_update(None, true).unwrap().unwrap();
    ops.set_model_trace(revision(&ops), Schedule::default(), false)
        .unwrap();
    automatic
        .finish(Ok(Outcome::Install(update::fixture())))
        .unwrap();
    drop(automatic);
    assert!(!job.cancel.is_cancelled());
    assert_eq!(ops.snapshot()["modelTrace"]["builtin"], true);
    assert!(ops.snapshot()["modelTrace"]["checkedAt"].is_null());
    drop(job);
    let manual = |install| {
        ops.begin_trace_update(Some(revision(&ops)), install)
            .unwrap()
            .unwrap()
    };
    drop(manual(true));
    manual(false)
        .finish(Ok(Outcome::Available("b".repeat(40))))
        .unwrap();
    assert_eq!(
        ops.snapshot()["modelTrace"]["availableRevision"],
        "b".repeat(40)
    );
    assert_eq!(ops.snapshot()["modelTrace"]["builtin"], true);
    manual(true)
        .finish(Ok(Outcome::Install(update::fixture())))
        .unwrap();
    manual(true)
        .finish(Err(Error::new("MODEL_TRACE_DOWNLOAD", "offline")))
        .unwrap();
    assert_eq!(ops.snapshot()["modelTrace"]["updateError"], "offline");
    assert_eq!(ops.snapshot()["modelTrace"]["revision"], "b".repeat(40));
    assert_eq!(ops.snapshot()["active"], 0);
    ops.inner
        .lock()
        .unwrap()
        .db
        .execute("UPDATE model_trace_bundle SET payload=x'00'", [])
        .unwrap();
    drop(ops);
    let ops = Operations::open(dir.path()).unwrap();
    assert_eq!(ops.snapshot()["modelTrace"]["builtin"], true);
    assert!(
        ops.snapshot()["modelTrace"]["updateError"]
            .as_str()
            .unwrap()
            .contains("内置")
    );
    assert_eq!(ops.snapshot()["modelTrace"]["schedule"]["enabled"], true);
}

#[test]
fn storage_failure_does_not_publish_a_partial_update() {
    let (_dir, ops, _) = fixture();
    let run = ops.begin_trace_update(None, true).unwrap().unwrap();
    ops.inner.lock().unwrap().db.execute_batch("CREATE TRIGGER fail_update BEFORE INSERT ON model_trace_update BEGIN SELECT RAISE(ABORT,'fixture'); END").unwrap();
    assert_eq!(
        run.finish(Ok(Outcome::Install(update::fixture())))
            .unwrap_err()
            .code,
        "OPERATIONS_STORAGE"
    );
    drop(run);
    assert_eq!(ops.snapshot()["modelTrace"]["builtin"], true);
    assert!(ops.snapshot()["modelTrace"]["updating"].is_null());
    assert!(
        ops.snapshot()["modelTrace"]["updateError"]
            .as_str()
            .unwrap()
            .contains("保存失败")
    );
    assert!(ops.begin_trace_update(None, true).unwrap().is_none());
    assert_eq!(
        ops.inner
            .lock()
            .unwrap()
            .db
            .query_row("SELECT count(*) FROM model_trace_bundle", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn each_ready_account_checks_once_even_with_recent_evidence_and_busy_capacity() {
    let (dir, ops, id) = fixture();
    let model = Schedule::default().model;
    let run = ops
        .trace_start(id, model.clone(), true, CancellationToken::new())
        .unwrap();
    run.lease(1).unwrap().complete(Ok(())).unwrap();
    run.finish(Ok(verdict(Some(&model)))).unwrap();
    drop(run);
    ops.trace_account_ready(id, false);
    assert!(ops.trace_due().is_empty());
    drop(ops);
    let ops = Operations::open(dir.path()).unwrap();
    let expected = vec![(id, model.clone())];
    assert!(ops.trace_due().is_empty());
    let access = caller(&ops, 0);
    let active = ops.acquire_client(id, &access).await.unwrap();
    ops.trace_account_ready(id, false);
    assert_eq!(ops.trace_due(), expected);
    drop(active);
    assert_eq!(ops.trace_due(), expected);
    let abandoned = ops
        .trace_start(id, model.clone(), true, CancellationToken::new())
        .unwrap();
    drop(abandoned);
    assert_eq!(ops.trace_due(), expected);
    let manual = ops
        .trace_start(id, model.clone(), false, CancellationToken::new())
        .unwrap();
    manual.lease(1).unwrap().complete(Ok(())).unwrap();
    manual.finish(Ok(verdict(None))).unwrap();
    drop(manual);
    assert!(ops.trace_due().is_empty());
    ops.trace_account_stopped(id);
    assert!(ops.trace_due().is_empty());
    ops.trace_account_ready(id, false);
    assert_eq!(ops.trace_due(), expected);
    ops.set_account_activation(id, revision(&ops), false, None)
        .unwrap();
    ops.trace_account_ready(id, false);
    assert!(ops.trace_due().is_empty());
    ops.set_account_activation(id, revision(&ops), true, None)
        .unwrap();
    assert!(ops.trace_due().is_empty());
    ops.trace_account_ready(id, false);
    assert_eq!(ops.trace_due(), expected);
    ops.set_model_trace(revision(&ops), disabled(), true)
        .unwrap();
    assert!(ops.trace_due().is_empty());
    drop(ops);
    let ops = Operations::open(dir.path()).unwrap();
    ops.trace_account_ready(id, false);
    assert!(ops.trace_due().is_empty());
    assert_eq!(ops.snapshot()["modelTrace"]["schedule"]["enabled"], false);
    ops.set_model_trace(revision(&ops), Schedule::default(), true)
        .unwrap();
    assert!(ops.trace_due().is_empty());
    ops.inner
        .lock()
        .unwrap()
        .runtime
        .model_trace
        .reports
        .get_mut(&id)
        .unwrap()
        .checked
        .insert(model, now_ms() - 86_400_000);
    assert_eq!(ops.trace_due(), expected);
    let access = caller(&ops, 0);
    let active = ops.acquire_client(id, &access).await.unwrap();
    assert_eq!(ops.trace_due(), expected);
    let run = ops
        .trace_start(id, expected[0].1.clone(), true, CancellationToken::new())
        .unwrap();
    let probe = run.lease(1).unwrap();
    assert_eq!(ops.snapshot()["active"], 1);
    probe.complete(Ok(())).unwrap();
    active.complete(Ok(())).unwrap();
}

fn caller(ops: &Operations, limit: u32) -> crate::operations::ClientAccess {
    let key = ops
        .create_api_key(
            serde_json::from_value(json!({
                "name":"caller", "groupIds": [DEFAULT_GROUP], "maxConcurrency":limit
            }))
            .unwrap(),
        )
        .unwrap();
    ops.authenticate_api_key(&key.secret).unwrap()
}

#[tokio::test(start_paused = true)]
async fn manual_and_automatic_probes_bypass_full_limits_and_runnable_waiters() {
    let (_dir, ops, id) = fixture();
    let model = Schedule::default().model;
    ops.set_account(
        id,
        crate::operations::AccountInput {
            revision: revision(&ops),
            enabled: true,
            max_concurrency: 1,
            group_id: DEFAULT_GROUP,
        },
    )
    .unwrap();
    ops.set_global(revision(&ops), 1).unwrap();
    let access = caller(&ops, 1);
    let active = ops.acquire_client(id, &access).await.unwrap();
    let mut waiting = Box::pin(ops.acquire_client(id, &access));
    assert!(futures_util::poll!(&mut waiting).is_pending());
    assert_eq!(ops.trace_due(), vec![(id, model.clone())]);
    let run = ops
        .trace_start(id, model.clone(), true, CancellationToken::new())
        .unwrap();
    let first = run.lease(1).unwrap();
    assert_eq!(ops.snapshot()["active"], 1);
    assert_eq!(ops.snapshot()["queued"], 1);
    first.complete(Ok(())).unwrap();
    active.complete(Ok(())).unwrap();
    // The queued client is now runnable. Neither request needs to yield to the other.
    let second = run.next_lease(2).await.unwrap();
    let client = waiting.await.unwrap();
    second.complete(Ok(())).unwrap();
    run.next_lease(3).await.unwrap().complete(Ok(())).unwrap();
    drop(run);
    let manual = ops
        .trace_start(id, model, false, CancellationToken::new())
        .unwrap();
    manual.lease(1).unwrap().complete(Ok(())).unwrap();
    client.complete(Ok(())).unwrap();
    assert_eq!(ops.snapshot()["active"], 0);
    assert_eq!(ops.snapshot()["queued"], 0);
    ops.require_account_idle(id).unwrap();
}

#[tokio::test(start_paused = true)]
async fn automatic_probes_wait_for_exclusive_maintenance_and_honor_timeout_and_cancel() {
    let (_dir, ops, id) = fixture();
    let model = Schedule::default().model;
    let wake = ops.trace_signal();
    wake.notified().await;
    let maintenance = || {
        ops.begin_account_maintenance(id, "management", "auto_start")
            .unwrap()
    };
    let run = ops
        .trace_start(id, model.clone(), true, CancellationToken::new())
        .unwrap();
    let busy = maintenance();
    assert_eq!(run.lease(1).err().unwrap().code, "CONCURRENCY_LIMIT");
    drop(run);
    assert!(ops.trace_due().is_empty());
    drop(busy);
    tokio::time::timeout(std::time::Duration::from_secs(1), wake.notified())
        .await
        .unwrap();
    assert_eq!(ops.trace_due(), vec![(id, model.clone())]);
    let run = ops
        .trace_start(id, model, true, CancellationToken::new())
        .unwrap();
    run.lease(1).unwrap().complete(Ok(())).unwrap();
    let busy = maintenance();
    let mut next = Box::pin(run.next_lease(2));
    assert!(futures_util::poll!(&mut next).is_pending());
    drop(busy);
    next.await.unwrap().complete(Ok(())).unwrap();
    let busy = maintenance();
    assert_eq!(run.next_lease(3).await.err().unwrap().code, "QUEUE_TIMEOUT");
    let mut last = Box::pin(run.next_lease(3));
    assert!(futures_util::poll!(&mut last).is_pending());
    ops.cancel_trace(id).unwrap();
    assert_eq!(last.await.err().unwrap().code, "REQUEST_CANCELLED");
    drop(busy);
    let count: u32 = ops
        .inner
        .lock()
        .unwrap()
        .db
        .query_row(
            "SELECT count(*) FROM requests WHERE action='model_trace'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 2);
    ops.require_account_idle(id).unwrap();
}

#[test]
fn trace_efforts_default_to_low_and_reject_removed_levels_on_save_and_load() {
    let (_dir, ops, _) = fixture();
    let base = revision(&ops);
    let mut schedule = json!({"enabled":true,"intervalHours":24,"model":Schedule::default().model});
    let parsed: Schedule = serde_json::from_value(schedule.clone()).unwrap();
    assert_eq!(parsed.reasoning_effort.as_deref(), Some("low"));
    for effort in ["none", "minimal", "ultra", "persistent"] {
        schedule["reasoningEffort"] = json!(effort);
        let edit = serde_json::from_value(schedule.clone()).unwrap();
        assert_eq!(
            ops.set_model_trace(base, edit, true).unwrap_err().code,
            "INVALID_INPUT"
        );
        let mut stored = serde_json::to_value(Settings::default()).unwrap();
        stored["modelTrace"] = schedule.clone();
        assert!(serde_json::from_value::<Settings>(stored).is_err());
    }
    for effort in [
        None,
        Some("low"),
        Some("medium"),
        Some("high"),
        Some("xhigh"),
        Some("max"),
    ] {
        schedule["reasoningEffort"] = json!(effort);
        let edit = serde_json::from_value(schedule.clone()).unwrap();
        ops.set_model_trace(revision(&ops), edit, true).unwrap();
        assert_eq!(ops.snapshot()["modelTrace"]["schedule"], schedule);
    }
}

#[test]
fn effort_is_pinned_per_run_and_persists_for_the_next_run() {
    let (dir, ops, id) = fixture();
    let model = Schedule::default().model;
    let set = |value: &str| {
        ops.set_model_trace(
            revision(&ops),
            Schedule {
                reasoning_effort: Some(value.to_owned()),
                ..Default::default()
            },
            true,
        )
        .unwrap()
    };
    let run = ops
        .trace_start(id, model.clone(), true, CancellationToken::new())
        .unwrap();
    run.lease(1).unwrap().complete(Ok(())).unwrap();
    set("high");
    assert!(!run.cancel.is_cancelled());
    assert_eq!(run.reasoning_effort.as_deref(), Some("low"));
    assert_eq!(
        ops.snapshot()["accounts"][0]["modelTrace"]["running"]["reasoningEffort"],
        "low"
    );
    for round in 2..=3 {
        run.lease(round).unwrap().complete(Ok(())).unwrap();
    }
    run.finish(Ok(verdict(None))).unwrap();
    drop(run);
    assert!(ops.trace_due().is_empty());
    drop(ops);
    let ops = Operations::open(dir.path()).unwrap();
    assert_eq!(
        ops.snapshot()["accounts"][0]["modelTrace"]["report"]["latest"]["reasoningEffort"],
        "low"
    );
    let next = ops
        .trace_start(id, model, false, CancellationToken::new())
        .unwrap();
    assert_eq!(next.reasoning_effort.as_deref(), Some("high"));
}

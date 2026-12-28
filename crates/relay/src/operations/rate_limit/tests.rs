use super::*;
use crate::{
    error::Error,
    execution::ExecutionOutcome,
    operations::{AccountInput, ApiKeyCreate, ClientAccess, DEFAULT_GROUP, Lease, RoutingRequest},
    provider::Execution,
};
use serde_json::{Value, json};
use std::sync::Arc;

struct Fixture {
    _root: tempfile::TempDir,
    ops: Arc<Operations>,
    access: ClientAccess,
    a: Uuid,
    b: Uuid,
}
impl Fixture {
    fn new(execution: Execution, auth: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let ops = Operations::open(root.path()).unwrap();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        ops.register_accounts(&[(a, "a".into()), (b, "b".into())])
            .unwrap();
        let provider = Provider {
            execution,
            id: "openai".into(),
            model: "fixture".into(),
            base_url: "https://example.invalid/v1".into(),
            auth: auth.into(),
            forward_headers: vec![],
            required_headers: vec![],
            mcp_servers: vec![],
        };
        for id in [a, b] {
            ops.set_inference_route(id, revision(&ops), Some(provider.clone()))
                .unwrap();
            ops.set_account(
                id,
                AccountInput {
                    revision: revision(&ops),
                    group_id: DEFAULT_GROUP,
                    enabled: true,
                    max_concurrency: 3,
                },
            )
            .unwrap();
        }
        let key = ops
            .create_api_key(ApiKeyCreate {
                denied_models: vec![],
                fast_mode: false,
                name: "rate-limit".into(),
                group_ids: vec![DEFAULT_GROUP],
                models: vec![],
                expires_in_days: None,
                max_concurrency: 0,
            })
            .unwrap();
        let access = ops.authenticate_api_key(&key.secret).unwrap();
        Self {
            _root: root,
            ops,
            access,
            a,
            b,
        }
    }
    async fn acquire(&self, account: Uuid) -> Lease {
        self.ops
            .acquire_inference_on(&self.access, request(), Some(account))
            .await
            .unwrap()
    }
    fn expire(&self) {
        let mut inner = self.ops.inner.lock().unwrap();
        let state = inner.runtime.rate_limits.get_mut(&self.a).unwrap();
        let Phase::Cooling { until, .. } = &mut state.phase else {
            panic!("expected cooldown")
        };
        *until = Instant::now() - Duration::from_secs(1);
    }
    fn health(&self) -> Value {
        let inner = self.ops.inner.lock().unwrap();
        runtime::health_view(
            &inner,
            inner
                .settings
                .accounts
                .iter()
                .find(|a| a.id == self.a)
                .unwrap(),
        )
    }
}
fn revision(ops: &Operations) -> u64 {
    ops.snapshot()["revision"].as_u64().unwrap()
}
fn request() -> RoutingRequest {
    RoutingRequest {
        id: Uuid::new_v4(),
        model: "fixture".into(),
        ..Default::default()
    }
}
fn limited(lease: Lease) {
    lease
        .finish_execution(
            &ExecutionOutcome::failed(crate::execution::native_failure(&json!({
                "codexErrorInfo":"rateLimitExceeded"
            }))),
            None,
        )
        .unwrap();
}

#[tokio::test]
async fn default_model_changes_do_not_bypass_an_account_cooldown() {
    let f = Fixture::new(Execution::Native, "native-chatgpt:fixture");
    limited(f.acquire(f.a).await);
    let mut provider = f.ops.configured_provider(f.a).unwrap();
    provider.model = "new-native-default".into();
    f.ops
        .set_inference_route(f.a, revision(&f.ops), Some(provider.clone()))
        .unwrap();
    assert_eq!(f.health()["state"], "cooling");
    assert_eq!(f.health()["rateLimitFailures"], 1);
    provider.auth = "native-chatgpt:new-identity".into();
    f.ops
        .set_inference_route(f.a, revision(&f.ops), Some(provider))
        .unwrap();
    assert_eq!(f.health()["state"], "available");
}

#[tokio::test]
async fn rate_limit_cools_only_the_login_account_and_routes_new_work_to_its_sibling() {
    let f = Fixture::new(Execution::Native, "native-chatgpt:fixture");
    limited(f.acquire(f.a).await);
    let health = f.health();
    assert_eq!(health["state"], "cooling");
    assert_eq!(health["reason"], "UPSTREAM_RATE_LIMITED");
    assert_eq!(health["rateLimitFailures"], 1);
    assert_eq!(health["sharedUpstream"], false);
    let remaining = health["retryAt"].as_u64().unwrap() - crate::now_ms();
    assert!((28_000..=30_000).contains(&remaining));
    let next = f.ops.acquire_inference(&f.access, request()).await.unwrap();
    assert_eq!(
        next.account_id,
        Some(f.b),
        "same provider URL must not cool other accounts"
    );
    next.complete(Ok(())).unwrap();
    assert_eq!(f.health()["state"], "cooling");
    assert_eq!(f.ops.snapshot()["active"], 0);
}

#[tokio::test(start_paused = true)]
async fn api_credentials_receive_account_local_cooldown_and_recover() {
    for (execution, auth) in [
        (Execution::ApiKey, "api-key"),
        (Execution::Native, "native-api-key"),
        (Execution::Native, "native-bearer"),
    ] {
        let f = Fixture::new(execution, auth);
        let mut lease = f.acquire(f.a).await;
        lease.retry_after =
            codex_http_client::RetryAfter::from_delay(std::time::Duration::from_secs(7));
        limited(lease);
        assert_eq!(f.health()["state"], "cooling");
        let other = f.ops.acquire_inference(&f.access, request()).await.unwrap();
        assert_eq!(other.account_id, Some(f.b));
        other.complete(Ok(())).unwrap();
        tokio::time::advance(Duration::from_secs(7)).await;
        assert_eq!(f.health()["state"], "halfOpen");
        f.acquire(f.a).await.complete(Ok(())).unwrap();
        assert_eq!(f.health()["recoveryConcurrency"], 1);
    }
}

#[tokio::test]
async fn concurrent_failures_share_a_window_and_late_success_cannot_clear_it() {
    let f = Fixture::new(Execution::Native, "chatgpt");
    let first = f.acquire(f.a).await;
    let second = f.acquire(f.a).await;
    let late_success = f.acquire(f.a).await;
    limited(first);
    limited(second);
    assert_eq!(f.health()["rateLimitFailures"], 1);
    f.expire();
    {
        let inner = f.ops.inner.lock().unwrap();
        let account = inner
            .settings
            .accounts
            .iter()
            .find(|a| a.id == f.a)
            .unwrap();
        assert!(
            !available(&inner, account),
            "old requests must drain before a probe"
        );
    }
    late_success.complete(Ok(())).unwrap();
    assert_eq!(f.health()["state"], "halfOpen");
    let probe = f.acquire(f.a).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(40), f.acquire(f.a))
            .await
            .is_err()
    );
    assert_eq!(
        f.ops.snapshot()["queued"],
        0,
        "cancelled waiter must release its record"
    );
    limited(probe);
    assert_eq!(f.health()["rateLimitFailures"], 2);
    let remaining = f.health()["retryAt"].as_u64().unwrap() - crate::now_ms();
    assert!((58_000..=60_000).contains(&remaining));
}

#[tokio::test]
async fn recovery_backoff_is_capped_and_success_restores_parallel_capacity() {
    let f = Fixture::new(Execution::Native, "chatgpt");
    for seconds in [30, 60, 120, 240, 300, 300] {
        limited(f.acquire(f.a).await);
        let remaining = f.health()["retryAt"].as_u64().unwrap() - crate::now_ms();
        assert!((seconds * 1000 - 2000..=seconds * 1000).contains(&remaining));
        f.expire();
    }
    f.acquire(f.a).await.complete(Ok(())).unwrap();
    assert_eq!(f.health()["state"], "available");
    for limit in [1, 2] {
        assert_eq!(f.health()["recoveryConcurrency"], limit);
        for _ in 0..limit {
            f.acquire(f.a).await.complete(Ok(())).unwrap();
        }
    }
    assert_eq!(f.health()["recoveryConcurrency"], Value::Null);
    let one = f.acquire(f.a).await;
    let two = f.acquire(f.a).await;
    let three = f.acquire(f.a).await;
    assert_eq!(f.ops.snapshot()["active"], 3);
    one.complete(Ok(())).unwrap();
    two.complete(Ok(())).unwrap();
    limited(three);
    assert_eq!(
        f.health()["rateLimitFailures"],
        1,
        "successful recovery resets the exponent"
    );
}

#[tokio::test]
async fn queued_recovery_is_single_flight_and_dropped_probe_does_not_stick() {
    let f = Fixture::new(Execution::Native, "chatgpt");
    limited(f.acquire(f.a).await);
    let mut jobs = tokio::task::JoinSet::new();
    for _ in 0..3 {
        let (ops, access, account) = (f.ops.clone(), f.access.clone(), f.a);
        jobs.spawn(async move {
            ops.acquire_inference_on(&access, request(), Some(account))
                .await
                .unwrap()
        });
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while f.ops.snapshot()["queued"] != 3 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    f.expire();
    f.ops.changed.notify_waiters();
    let probe = tokio::time::timeout(Duration::from_secs(2), jobs.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(f.ops.snapshot()["active"], 1);
    assert_eq!(f.ops.snapshot()["queued"], 2);
    drop(probe);
    let next = tokio::time::timeout(Duration::from_secs(2), jobs.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(f.health()["state"], "halfOpen");
    next.complete(Ok(())).unwrap();
    jobs.join_next()
        .await
        .unwrap()
        .unwrap()
        .complete(Ok(()))
        .unwrap();
    assert_eq!(f.health()["state"], "available");
    assert_eq!(f.ops.snapshot()["active"], 0);
    assert_eq!(f.ops.snapshot()["queued"], 0);
}

#[tokio::test]
async fn stale_results_cannot_cool_a_changed_route_and_local_rejections_do_not_cool() {
    let f = Fixture::new(Execution::Native, "chatgpt");
    let old = f.acquire(f.a).await;
    // Simulate a late result from a replaced route without relying on maintenance timing.
    f.ops
        .inner
        .lock()
        .unwrap()
        .settings
        .accounts
        .iter_mut()
        .find(|a| a.id == f.a)
        .unwrap()
        .route
        .as_mut()
        .unwrap()
        .auth = "native-chatgpt:new-identity".into();
    limited(old);
    assert_eq!(f.health()["state"], "available");
    for code in [
        "QUEUE_FULL",
        "REQUEST_CANCELLED",
        "INVALID_INPUT",
        "UPSTREAM_SESSION_BUDGET_EXHAUSTED",
    ] {
        let error = f
            .acquire(f.a)
            .await
            .complete::<()>(Err(Error::new(code, "fixture")))
            .unwrap_err();
        assert_eq!(error.code, code);
        assert_eq!(f.health()["state"], "available");
        assert_eq!(f.ops.quota(f.a).unwrap()["blocked"], false);
    }
    f.acquire(f.a)
        .await
        .complete::<()>(Err(Error::new("UPSTREAM_RATE_LIMITED", "fixture")))
        .unwrap_err();
    assert_eq!(
        f.health()["state"],
        "cooling",
        "preparation errors also settle through the cooldown path"
    );
}

#[tokio::test(start_paused = true)]
async fn siwc_native_usage_limit_cools_down_only_the_reporting_route() {
    let f = Fixture::new(Execution::Native, "siwc:fixture");
    let error = crate::profiles::siwc::request_error(crate::execution::native_failure(
        &json!({"codexErrorInfo":"usageLimitExceeded"}),
    ));
    assert_eq!(error.code, "UPSTREAM_RATE_LIMITED");
    assert!(error.message.contains("应用"));
    assert_eq!(error.retry_seconds(), None);
    f.acquire(f.a)
        .await
        .finish_execution(&ExecutionOutcome::failed(error), None)
        .unwrap();
    assert_eq!(f.health()["state"], "cooling");
    let q = f.ops.quota(f.a).unwrap();
    assert_eq!(q["blocked"], false);
    assert!(q["retryAt"].is_null());
    assert!(f.ops.requested_quota_refreshes().is_empty());
    assert!(f.ops.quota_refresh_state(f.a).is_none());
    f.acquire(f.b).await.complete(Ok(())).unwrap();
}

#[tokio::test(start_paused = true)]
async fn exhausted_turn_blocks_before_dispatch_and_late_success_cannot_clear_it() {
    let f = Fixture::new(Execution::Native, "native-chatgpt:fixture");
    let first = f.acquire(f.a).await;
    let second = f.acquire(f.a).await;
    let late = f.acquire(f.a).await;
    let signal = f.ops.quota_refresh_signal();
    let error = crate::execution::native_failure(&json!({"codexErrorInfo":"usageLimitExceeded"}));
    first
        .finish_execution(&ExecutionOutcome::failed(error.clone()), None)
        .unwrap();
    assert_eq!(f.ops.quota(f.a).unwrap()["blocked"], true);
    assert_eq!(f.ops.quota(f.b).unwrap()["blocked"], false);
    assert_eq!(
        f.health()["state"],
        "available",
        "quota blocking is separate from 429 cooldown"
    );
    assert_eq!(f.ops.snapshot()["active"], 2);
    tokio::time::timeout(Duration::from_secs(1), signal.notified())
        .await
        .unwrap();
    second.complete::<()>(Err(error)).unwrap_err();
    late.complete(Ok(())).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(1), signal.notified())
            .await
            .is_err()
    );
    assert_eq!(f.ops.requested_quota_refreshes(), vec![f.a]);
    let next = f.ops.acquire_inference(&f.access, request()).await.unwrap();
    assert_eq!(next.account_id, Some(f.b));
    next.complete(Ok(())).unwrap();
    // A bound request cannot move to B or bypass the block. Dropping its wait releases the queue entry.
    assert!(
        tokio::time::timeout(Duration::from_millis(10), f.acquire(f.a))
            .await
            .is_err()
    );
    assert_eq!(f.ops.snapshot()["active"], 0);
    assert_eq!(f.ops.snapshot()["queued"], 0);
    assert_eq!(
        f.ops.statistics(Default::default()).unwrap()["summary"]["total"],
        5
    );
}

#[tokio::test]
async fn exhaustion_ignores_stale_routes_and_non_chatgpt_credentials() {
    for (execution, auth) in [
        (Execution::ApiKey, "api-key"),
        (Execution::Native, "native-api-key"),
        (Execution::Native, "chatgpt"),
    ] {
        let f = Fixture::new(execution, auth);
        let lease = f.acquire(f.a).await;
        if auth == "chatgpt" {
            f.ops
                .inner
                .lock()
                .unwrap()
                .active
                .get_mut(&lease.request_id())
                .unwrap()
                .stale_proxy = true;
        }
        lease
            .complete::<()>(Err(Error::new("UPSTREAM_QUOTA_EXHAUSTED", "fixture")))
            .unwrap_err();
        assert_eq!(f.ops.quota(f.a).unwrap()["blocked"], false);
        assert!(f.ops.requested_quota_refreshes().is_empty());
    }
}

#[test]
fn native_rate_limit_classification_uses_only_structured_evidence() {
    for variant in [
        "httpConnectionFailed",
        "responseStreamConnectionFailed",
        "responseStreamDisconnected",
        "responseTooManyFailedAttempts",
    ] {
        assert_eq!(
            crate::execution::native_failure(
                &json!({"codexErrorInfo":{variant:{"httpStatusCode":429}}})
            )
            .code,
            "UPSTREAM_RATE_LIMITED"
        );
    }
    for error in [
        json!({"message":"429 rate limit retry in 300 seconds"}),
        json!({"codexErrorInfo":{"other":{"httpStatusCode":429}}}),
        json!({"codexErrorInfo":{"httpConnectionFailed":{"httpStatusCode":500}}}),
    ] {
        assert_ne!(
            crate::execution::native_failure(&error).code,
            "UPSTREAM_RATE_LIMITED"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn recovery_caps_bound_and_group_work_and_counts_only_successful_client_requests() {
    let f = Fixture::new(Execution::Native, "chatgpt");
    f.ops
        .set_account(
            f.a,
            AccountInput {
                revision: revision(&f.ops),
                group_id: DEFAULT_GROUP,
                enabled: true,
                max_concurrency: 8,
            },
        )
        .unwrap();
    let first = f.acquire(f.a).await;
    let sibling = f.acquire(f.a).await;
    limited(first);
    limited(sibling);
    tokio::time::advance(Duration::from_secs(30)).await;
    f.acquire(f.a).await.complete(Ok(())).unwrap();
    assert_eq!(f.health()["recoveryConcurrency"], 4);
    let mut leases = Vec::new();
    for _ in 0..4 {
        leases.push(f.acquire(f.a).await);
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(10), f.acquire(f.a))
            .await
            .is_err()
    );
    let other = f.ops.acquire_inference(&f.access, request()).await.unwrap();
    assert_eq!(other.account_id, Some(f.b));
    other.complete(Ok(())).unwrap();
    drop(leases.pop().unwrap());
    f.ops
        .begin(Some(f.a), None, "management", "quota_refresh", false)
        .unwrap()
        .complete(Ok(()))
        .unwrap();
    for lease in leases {
        lease.complete(Ok(())).unwrap();
    }
    assert_eq!(f.health()["recoveryConcurrency"], 4);
    f.acquire(f.a).await.complete(Ok(())).unwrap();
    assert_eq!(f.health()["recoveryConcurrency"], 5);
    limited(f.acquire(f.a).await);
    tokio::time::advance(Duration::from_secs(30)).await;
    f.acquire(f.a).await.complete(Ok(())).unwrap();
    assert_eq!(f.health()["recoveryConcurrency"], 2);
    assert_eq!(f.ops.account_policy(f.a).unwrap().max_concurrency, 8);
    assert_eq!(f.ops.snapshot()["active"], 0);
    assert_eq!(f.ops.snapshot()["queued"], 0);
}

#[tokio::test(start_paused = true)]
async fn cooldown_rejection_uses_earliest_eligible_deadline_and_preserves_binding() {
    let f = Fixture::new(Execution::Native, "chatgpt");
    f.ops.set_queue(revision(&f.ops), 64, 10).unwrap();
    limited(f.acquire(f.a).await);
    tokio::time::advance(Duration::from_millis(5_300)).await;
    limited(f.acquire(f.b).await);
    let start = Instant::now();
    for (bound, seconds) in [(None, 25), (Some(f.b), 30)] {
        let req = request();
        let id = req.id;
        let error = f
            .ops
            .acquire_inference_on(&f.access, req, bound)
            .await
            .err()
            .unwrap();
        assert_eq!(error.code, "ACCOUNT_COOLDOWN");
        assert_eq!(error.retry_seconds(), Some(seconds));
        assert_eq!(Instant::now(), start);
        let inner = f.ops.inner.lock().unwrap();
        let row: (String, String, i64) = inner
            .db
            .query_row(
                "SELECT status,error_code,wait_ms FROM requests WHERE id=?1",
                [id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(row, ("rejected".into(), "ACCOUNT_COOLDOWN".into(), 0));
    }
    f.ops.set_queue(revision(&f.ops), 64, 26).unwrap();
    let probe = f.ops.acquire_inference(&f.access, request()).await.unwrap();
    assert_eq!(probe.account_id, Some(f.a));
    assert!(start.elapsed() >= Duration::from_millis(24_700));
    probe.complete(Ok(())).unwrap();
    assert_eq!(f.ops.snapshot()["queued"], 0);
}

#[tokio::test(start_paused = true)]
async fn backup_group_cooldown_wakes_a_waiter_queued_under_the_primary() {
    let f = Fixture::new(Execution::ApiKey, "api-key");
    let ops = &f.ops;
    let backup = ops
        .save_group(
            None,
            crate::operations::GroupInput {
                revision: revision(ops),
                name: "backup".into(),
                enabled: true,
                models: None,
                denied_models: None,
            },
        )
        .unwrap();
    for (id, group_id) in [(f.a, DEFAULT_GROUP), (f.b, backup)] {
        ops.set_account(
            id,
            AccountInput {
                revision: revision(ops),
                group_id,
                enabled: true,
                max_concurrency: 1,
            },
        )
        .unwrap();
    }
    ops.set_queue(revision(ops), 5, 1).unwrap();
    let key = ops
        .create_api_key(
            serde_json::from_value(json!({
                "name":"ordered", "groupIds":[DEFAULT_GROUP,backup]
            }))
            .unwrap(),
        )
        .unwrap();
    let access = ops.authenticate_api_key(&key.secret).unwrap();
    let first = ops.acquire_inference(&access, request()).await.unwrap();
    let second = ops.acquire_inference(&access, request()).await.unwrap();
    assert_eq!(
        (first.account_id, second.account_id),
        (Some(f.a), Some(f.b))
    );
    let mut waiting = Box::pin(ops.acquire_inference(&access, request()));
    assert!(futures_util::poll!(&mut waiting).is_pending());
    assert_eq!(
        ops.queue(Default::default()).unwrap()["records"][0]["groupId"],
        json!(DEFAULT_GROUP)
    );
    limited(first);
    assert!(futures_util::poll!(&mut waiting).is_pending());
    // The next periodic check would land on the original deadline.
    tokio::time::advance(Duration::from_millis(850)).await;
    assert!(futures_util::poll!(&mut waiting).is_pending());
    limited(second);
    let error = waiting.await.err().unwrap();
    assert_eq!(error.code, "ACCOUNT_COOLDOWN");
    assert_eq!(error.retry_seconds(), Some(30));
    assert_eq!(ops.snapshot()["queued"], 0);
    assert_eq!(ops.snapshot()["active"], 0);
}

#[tokio::test(start_paused = true)]
async fn busy_sibling_keeps_queue_eligible_until_it_also_cools() {
    let f = Fixture::new(Execution::Native, "chatgpt");
    f.ops.set_queue(revision(&f.ops), 64, 10).unwrap();
    limited(f.acquire(f.a).await);
    let one = f.acquire(f.b).await;
    let two = f.acquire(f.b).await;
    let three = f.acquire(f.b).await;
    let req = request();
    let id = req.id;
    let pending = f.ops.acquire_inference(&f.access, req);
    tokio::pin!(pending);
    assert!(
        tokio::time::timeout(Duration::from_secs(2), &mut pending)
            .await
            .is_err()
    );
    assert_eq!(f.ops.snapshot()["queued"], 1);
    // Changing the policy must not extend the deadline of an existing waiter.
    f.ops.set_queue(revision(&f.ops), 64, 120).unwrap();
    limited(one);
    let error = pending.await.err().unwrap();
    assert_eq!(error.code, "ACCOUNT_COOLDOWN");
    assert_eq!(error.retry_seconds(), Some(28));
    assert_eq!(f.ops.snapshot()["queued"], 0);
    assert_eq!(
        f.ops
            .inner
            .lock()
            .unwrap()
            .db
            .query_row(
                "SELECT status FROM requests WHERE id=?1",
                [id.to_string()],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        "rejected"
    );
    drop((two, three));
    assert_eq!(f.ops.snapshot()["active"], 0);
}

async fn fail(f: &Fixture, code: &str) {
    f.acquire(f.a)
        .await
        .complete::<()>(Err(Error::new(code, "test")))
        .unwrap_err();
}

#[tokio::test(start_paused = true)]
async fn credential_isolation_preserves_binding_and_excludes_stale_success() {
    let f = Fixture::new(Execution::Native, "chatgpt");
    let old = f.acquire(f.a).await;
    fail(&f, "OAUTH_TOKEN_EXPIRED").await;
    old.complete(Ok(())).unwrap();
    assert_eq!(f.health()["reason"], "OAUTH_TOKEN_EXPIRED");
    let error = f
        .ops
        .acquire_inference_on(&f.access, request(), Some(f.a))
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, "ACCOUNT_ISOLATED");
    assert_eq!(error.retry_seconds(), Some(300));
    let other = f.ops.acquire_inference(&f.access, request()).await.unwrap();
    assert_eq!(other.account_id, Some(f.b));
    other.complete(Ok(())).unwrap();
    tokio::time::advance(Duration::from_secs(300)).await;
    let probe = f.acquire(f.a).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(1), f.acquire(f.a))
            .await
            .is_err()
    );
    drop(probe);
    assert_eq!(f.health()["state"], "halfOpen");
    f.acquire(f.a).await.complete(Ok(())).unwrap();
    assert_eq!(f.health()["state"], "available");
    fail(&f, "UPSTREAM_ACCOUNT_DISABLED").await;
    assert_eq!(f.health()["reason"], "UPSTREAM_ACCOUNT_DISABLED");
    let mut provider = f.ops.configured_provider(f.a).unwrap();
    provider.auth = "native-chatgpt:changed".into();
    f.ops
        .set_inference_route(f.a, revision(&f.ops), Some(provider))
        .unwrap();
    assert_eq!(f.health()["state"], "available");
}

#[tokio::test(start_paused = true)]
async fn transient_faults_need_three_failures_and_model_denial_is_scoped() {
    let f = Fixture::new(Execution::ApiKey, "api-key");
    fail(&f, "UPSTREAM_PERMISSION_DENIED").await;
    assert_eq!(f.health()["state"], "available");
    fail(&f, "UPSTREAM_MODEL_DENIED").await;
    assert_eq!(f.health()["blockedModels"][0]["model"], "fixture");
    let error = f
        .ops
        .acquire_inference_on(&f.access, request(), Some(f.a))
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, "ACCOUNT_ISOLATED");
    let other = f.ops.acquire_inference(&f.access, request()).await.unwrap();
    assert_eq!(other.account_id, Some(f.b));
    drop(other);
    f.ops
        .acquire_inference_on(
            &f.access,
            RoutingRequest {
                model: "permitted".into(),
                ..request()
            },
            Some(f.a),
        )
        .await
        .unwrap()
        .complete(Ok(()))
        .unwrap();
    tokio::time::advance(Duration::from_secs(600)).await;
    assert_eq!(f.health()["blockedModels"], json!([]));
    let before = f.health()["referenceScore"].as_f64().unwrap();
    fail(&f, "UPSTREAM_TIMEOUT").await;
    assert!(f.health()["referenceScore"].as_f64().unwrap() < before);
    f.acquire(f.a).await.complete(Ok(())).unwrap();
    fail(&f, "UPSTREAM_TIMEOUT").await;
    fail(&f, "UPSTREAM_CONNECTION_FAILED").await;
    assert_eq!(f.health()["state"], "available");
    fail(&f, "UPSTREAM_UNAVAILABLE").await;
    assert_eq!(f.health()["state"], "cooling");
    tokio::time::advance(Duration::from_secs(30)).await;
    fail(&f, "UPSTREAM_TIMEOUT").await;
    assert_eq!(f.health()["reason"], "UPSTREAM_TIMEOUT");
    tokio::time::advance(Duration::from_secs(30)).await;
    f.acquire(f.a).await.complete(Ok(())).unwrap();
    assert_eq!(f.health()["state"], "available");
    assert_eq!(f.ops.snapshot()["active"], 0);
}

#[tokio::test]
async fn late_results_from_a_previous_proxy_cannot_reisolate_the_account() {
    use crate::app_server_proxy::{ProxyConfig, ProxyMode};
    let f = Fixture::new(Execution::ApiKey, "key");
    let denied = f.acquire(f.a).await;
    let limited_request = f.acquire(f.a).await;
    for config in [
        ProxyConfig {
            mode: ProxyMode::Direct,
            url: String::new(),
        },
        ProxyConfig::default(),
    ] {
        let generation = f
            .ops
            .set_account_proxy(f.a, revision(&f.ops), config)
            .unwrap()
            .unwrap();
        f.ops.finish_proxy_switch(f.a, generation, Ok(()));
    }
    denied
        .complete::<()>(Err(Error::new("UPSTREAM_AUTH_FAILED", "old proxy")))
        .unwrap_err();
    limited(limited_request);
    assert_eq!(f.health()["state"], "available");
    assert_eq!(f.ops.snapshot()["active"], 0);
    fail(&f, "UPSTREAM_AUTH_FAILED").await;
    assert_eq!(f.health()["state"], "cooling");
}

#[tokio::test(start_paused = true)]
async fn delayed_settlement_keeps_the_original_deadline_even_after_a_completed_sample() {
    let f = Fixture::new(Execution::Native, "native-chatgpt:fixture");
    for code in ["server_is_overloaded", "policy_capacity_unavailable"] {
        let error = crate::upstream::response_error(
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            &json!({"error":{"code":code, "headers":{"Retry-After":90}}}),
        );
        f.acquire(f.a)
            .await
            .finish_execution(&ExecutionOutcome::failed(error), None)
            .unwrap();
        assert_eq!(f.health()["state"], "available");
    }
    let lease = f.acquire(f.a).await;
    let error = crate::upstream::response_error(
        axum::http::StatusCode::OK,
        &json!({
            "type":"response.failed", "response":{"error":{"code":"slow_down","headers":{"Retry-After":10}}}
        }),
    );
    let mut summary = crate::upstream::summary(
        &json!({"status":"failed","usage":{"input_tokens":3,"output_tokens":1,"total_tokens":4}}),
        None,
    );
    summary.outcome = "failed".into();
    summary.error_code = Some(error.code);
    summary.retry_after = error.retry_after;
    tokio::time::advance(Duration::from_secs(6)).await;
    let result = ExecutionOutcome {
        model: Ok(summary),
        cleanup_error: None,
    };
    assert_eq!(result.error().unwrap().retry_seconds(), Some(4));
    lease.finish_execution(&result, None).unwrap();
    assert_eq!(f.health()["state"], "cooling");
    let other = f.ops.acquire_inference(&f.access, request()).await.unwrap();
    assert_eq!(other.account_id, Some(f.b));
    other.complete(Ok(())).unwrap();
    tokio::time::advance(Duration::from_secs(4)).await;
    assert_eq!(f.health()["state"], "halfOpen");
    assert_eq!(f.ops.snapshot()["active"], 0);
}

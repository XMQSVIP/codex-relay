use super::AdminState;
use crate::error::{Error, Result};
use axum::{
    Json,
    extract::{Path, State},
};
use serde_json::Value;
use std::sync::Arc;
use uuid::Uuid;

const ACTIVE_REFRESH_MS: u64 = 5 * 60_000;
const IDLE_REFRESH_MS: u64 = 15 * 60_000;
const IDLE_AFTER_MS: u64 = 30 * 60_000;
const TRANSIENT_RETRY_MS: u64 = 60_000;
const MIN_REFRESH_MS: u64 = 30_000;

fn refresh_due(quota: &Value, now: u64, recently_used: impl FnOnce() -> bool) -> bool {
    let Some(last) = quota["lastAttemptAt"].as_u64().filter(|at| *at > 0) else {
        return true;
    };
    let age = now.saturating_sub(last);
    // Retry only quota reads after transient failures; the shared refresh
    // limiter and credential-change serialization still apply to every attempt.
    if age >= TRANSIENT_RETRY_MS
        && (quota["status"] == "retrying"
            || (quota["status"] == "error"
                && matches!(
                    quota["errorCode"].as_str(),
                    Some("RPC_TIMEOUT" | "QUOTA_TIMEOUT" | "RPC_CLOSED")
                )))
    {
        return true;
    }
    if age >= IDLE_REFRESH_MS
        || (quota["blocked"] == true
            && (quota["refreshRequested"] == true
                || quota["confirming"] == true && quota["status"] == "supported"
                || quota["retryAt"].as_u64().is_some_and(|at| at <= now))
            && age >= MIN_REFRESH_MS)
    {
        return true;
    }
    age >= ACTIVE_REFRESH_MS && recently_used()
}

pub(super) async fn read(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>> {
    Ok(Json(state.operations.quota(id)?))
}
pub(super) async fn require_active_query(state: &AdminState, id: Uuid) -> Result<()> {
    if state.profiles.is_siwc(id).await? {
        return Err(Error::new(
            "INVALID_INPUT",
            "SIWC 不支持主动查询额度、查询订阅或使用重置卡。请在 ChatGPT 设置的用量页面核对。",
        ));
    }
    Ok(())
}
pub(super) async fn refresh(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>> {
    require_active_query(&state, id).await?;
    // A browser disconnect must not drop a running inspection and skip its
    // backend cleanup. Keep the per-account guard until the worker returns.
    let worker = state.clone();
    state
        .tasks
        .spawn(async move { refresh_one(&worker, id).await })
        .await
        .map_err(|_| Error::new("SERVICE_SHUTDOWN", "额度刷新任务已结束。"))??;
    Ok(Json(state.operations.quota(id)?))
}
async fn require_reset_account(state: &AdminState, id: Uuid) -> Result<()> {
    require_active_query(state, id).await?;
    if state.profiles.is_api_key(id).await? {
        return Err(Error::new(
            "INVALID_INPUT",
            "API Key 账户不适用 ChatGPT 额度重置。",
        ));
    }
    Ok(())
}

pub(super) async fn consume_reset(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<Uuid>,
    Json(request): Json<crate::operations::quota::ResetRequest>,
) -> Result<Json<Value>> {
    require_reset_account(&state, id).await?;
    request.validate()?;
    state.tasks.clone().spawn(async move {
        let mut last = state.quota_refreshes.lock_account(id).await;
        let _permit = state.quota_refreshes.acquire().await?;
        let _setup = state.account_setup.lock().await;
        let provider = state.operations.configured_provider(id).ok_or_else(|| Error::new("INFERENCE_DISABLED", "请先配置账户接入。"))?;
        if !provider.auth.starts_with(crate::oauth::AUTH) && provider.auth != "chatgpt" {
            return Err(Error::new("RESET_UNSUPPORTED", "此提供方不支持 ChatGPT 重置卡。"));
        }
        let lease = state.operations.begin(Some(id), None, "management", "quota_reset", false)?;
        state.operations.prepare_reset(id, &request)?;
        let result = state.profiles.consume_quota_reset(id, &state.operations, &provider, &request).await;
        record_reset(&state, id, &result)?;
        *last = crate::now_ms();
        match result {
            Ok((outcome, refreshed)) => {
                lease.complete(Ok(()))?;
                Ok(Json(serde_json::json!({"outcome":outcome,"refreshed":refreshed,"quota":state.operations.quota(id)?})))
            }
            Err(error) => { let _ = lease.complete::<()>(Err(error.clone())); Err(error) }
        }
    }).await.map_err(|_| Error::new("RESET_UNCERTAIN", "连接中断，请使用原请求核验结果。"))?
}
pub(super) async fn read_automation(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>> {
    require_active_query(&state, id).await?;
    let mut value = serde_json::to_value(state.operations.reset_automation(id)?)?;
    value.as_object_mut().unwrap().remove("identity");
    value.as_object_mut().unwrap().remove("settled");
    Ok(Json(value))
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AutomationUpdate {
    enabled: bool,
    revision: u64,
}
pub(super) async fn update_automation(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<Uuid>,
    Json(input): Json<AutomationUpdate>,
) -> Result<Json<Value>> {
    require_reset_account(&state, id).await?;
    state
        .operations
        .set_reset_automation(id, input.enabled, input.revision)?;
    read_automation(State(state), Path(id)).await
}
fn record_reset(state: &AdminState, id: Uuid, result: &Result<(String, bool)>) -> Result<()> {
    match result {
        Ok((outcome, _)) => state.operations.finish_reset(id, outcome, true),
        Err(error) => state.operations.finish_reset(id, &error.code, false),
    }
}
async fn auto_reset(state: &Arc<AdminState>, id: Uuid) -> Result<()> {
    if state.profiles.is_api_key(id).await? || state.profiles.is_siwc(id).await? {
        return Ok(());
    }
    let mut last = state.quota_refreshes.lock_account(id).await;
    let _permit = state.quota_refreshes.acquire().await?;
    let _setup = state.account_setup.lock().await;
    if !state.operations.reset_auto_due(id, crate::now_ms()) {
        return Ok(());
    }
    let provider = state
        .operations
        .configured_provider(id)
        .ok_or_else(|| Error::new("INFERENCE_DISABLED", "请先配置账户接入。"))?;
    let lease = state
        .operations
        .begin(Some(id), None, "management", "quota_reset_auto", false)?;
    let result = async {
        // Re-read live inventory before planning; never consume from a stale UI snapshot.
        if let Err(error) = state
            .profiles
            .read_quota(id, &state.operations, &provider)
            .await
        {
            state
                .operations
                .quota_read_failed(id, &provider, &error.code)?;
            state.operations.defer_auto_reset(id)?;
            return Err(error);
        }
        let Some(request) = state.operations.plan_auto_reset(id, crate::now_ms())? else {
            return state.operations.defer_auto_reset(id);
        };
        state.operations.prepare_reset(id, &request)?;
        let result = state
            .profiles
            .consume_quota_reset(id, &state.operations, &provider, &request)
            .await;
        record_reset(state, id, &result)?;
        result.map(|_| ())
    }
    .await;
    *last = crate::now_ms();
    lease.complete(result)
}
pub(super) async fn refresh_one(state: &Arc<AdminState>, id: Uuid) -> Result<()> {
    refresh_account(state, id, false).await
}

async fn refresh_account(state: &Arc<AdminState>, id: Uuid, requested_only: bool) -> Result<()> {
    if state.profiles.is_api_key(id).await? || state.profiles.is_siwc(id).await? {
        return Ok(());
    }
    let mut last = state.quota_refreshes.lock_account(id).await;
    let skip = || {
        let now = crate::now_ms();
        now.saturating_sub(*last) < MIN_REFRESH_MS
            || state
                .operations
                .last_quota_attempt(id)
                .is_some_and(|t| now.saturating_sub(t) < MIN_REFRESH_MS)
            || requested_only
                && (state.shutdown.is_cancelled()
                    || state
                        .operations
                        .quota_refresh_state(id)
                        .is_none_or(|q| q["refreshRequested"] != true))
    };
    if skip() {
        return Ok(());
    }
    let _permit = state.quota_refreshes.acquire().await?;
    let _setup = state.inspection_guard(id).await?;
    // Another route for the same identity may have delivered an update while
    // we waited for a worker or for the credential guard.
    if skip() {
        return Ok(());
    }
    let provider = state
        .operations
        .configured_provider(id)
        .ok_or_else(|| Error::new("INFERENCE_DISABLED", "请先配置账号接入。"))?;
    let lease = state
        .operations
        .begin(Some(id), None, "management", "quota_refresh", false)?;
    *last = crate::now_ms();
    let result = state
        .profiles
        .read_quota(id, &state.operations, &provider)
        .await;
    if let Err(error) = &result
        && state
            .operations
            .quota_read_failed(id, &provider, &error.code)?
    {
        // Return the stale snapshot on the first transient setup failure, just
        // as when the native quota request itself is awaiting a retry.
        return lease.complete(Ok(()));
    }
    lease.complete(result)
}
pub(super) fn start(state: &Arc<AdminState>) {
    // Wake independently of the periodic scan, which may be busy with other
    // accounts. A request inside the 30s cooldown stays due for the next scan.
    let signal = state.operations.quota_refresh_signal();
    let weak = Arc::downgrade(state);
    let cancel = state.shutdown.clone();
    state.tasks.spawn(async move {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = signal.notified() => {}
            }
            let Some(state) = weak.upgrade() else {
                return;
            };
            for id in state.operations.requested_quota_refreshes() {
                if cancel.is_cancelled() {
                    return;
                }
                let _ = refresh_account(&state, id, true).await;
            }
        }
    });
    let weak = Arc::downgrade(state);
    let cancel = state.shutdown.clone();
    state.tasks.spawn(async move {
        loop {
            tokio::select! { _=cancel.cancelled()=>break, _=tokio::time::sleep(std::time::Duration::from_secs(30))=>{} }
            let Some(state)=weak.upgrade() else { break; };
            let mut due=Vec::new();
            for id in state.operations.enabled_route_ids() {
                let Some(q)=state.operations.quota_refresh_state(id) else { continue; };
                let now=crate::now_ms();
                if state.operations.reset_auto_due(id, now) {
                    // Do not cancel an in-flight redemption; its durable key survives shutdown.
                    let _ = auto_reset(&state, id).await;
                    if cancel.is_cancelled() { return; }
                    continue;
                }
                if state.operations.subscription_due(id, now, false) {
                    // Due subscription reads also use a separate backend; ongoing
                    // inference must not indefinitely postpone their refresh.
                    super::subscription::schedule(&state, id);
                }
                // Quota reads use a separate backend and do not reserve inference
                // capacity. A continuously busy account must still be refreshed.
                if !refresh_due(&q, now, || state.operations.account_recently_used(id, now.saturating_sub(IDLE_AFTER_MS)).unwrap_or(true))
                    && !state.profiles.official_refresh_due(id, now, &q).await { continue; }
                due.push(id);
            }
            use futures_util::StreamExt;
            let state=&state;
            let refreshes=futures_util::stream::iter(due).for_each_concurrent(2,|id| async move {
                let _=refresh_one(state,id).await;
            });
            tokio::select! {
                _=cancel.cancelled()=>return,
                _=refreshes=>{},
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn quota_and_subscription_have_independent_limits_and_cooldowns() {
        let dir = tempfile::tempdir().unwrap();
        let state = AdminState::new_with_network(4317, dir.path().join("accounts"), None, vec![])
            .await
            .unwrap();
        let id = Uuid::new_v4();
        let mut last = state.quota_refreshes.lock_account(id).await;
        *last = 42;
        let _permits = state.quota_refreshes.permits.try_acquire_many(2).unwrap();
        assert_eq!(state.quota_refreshes.permits.available_permits(), 0);
        assert_eq!(state.subscription_refreshes.permits.available_permits(), 2);
        let subscription = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            state.subscription_refreshes.lock_account(id),
        )
        .await
        .unwrap();
        assert_eq!(*subscription, 0);
        drop(last);
        assert_eq!(*state.quota_refreshes.lock_account(id).await, 42);
    }

    #[tokio::test]
    async fn exhausted_lease_wakes_refresh_immediately_and_rechecks_after_waiting() {
        use crate::operations::{ApiKeyCreate, DEFAULT_GROUP};
        let dir = tempfile::tempdir().unwrap();
        let state = AdminState::new_with_network(4317, dir.path().join("accounts"), None, vec![])
            .await
            .unwrap();
        let account = state
            .profiles
            .create_native_config("quota fixture")
            .await
            .unwrap();
        let id = account.id;
        let ops = &state.operations;
        ops.register_accounts(&[(id, account.name)]).unwrap();
        let provider: crate::provider::Provider = serde_json::from_value(json!({"id":"openai","model":"m","baseUrl":"http://127.0.0.1:9/v1","auth":"chatgpt","forwardHeaders":[],"requiredHeaders":[],"mcpServers":[]})).unwrap();
        ops.set_inference_route(
            id,
            ops.snapshot()["revision"].as_u64().unwrap(),
            Some(provider.clone()),
        )
        .unwrap();
        let key = ops
            .create_api_key(ApiKeyCreate {
                name: "fixture".into(),
                group_ids: vec![DEFAULT_GROUP],
                models: vec![],
                denied_models: vec![],
                expires_in_days: None,
                max_concurrency: 0,
                fast_mode: false,
            })
            .unwrap();
        let access = ops.authenticate_api_key(&key.secret).unwrap();
        // The same 429 for a named meter must leave other requests eligible.
        let body = br#"{"error":{"type":"usage_limit_reached"}}"#;
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("x-codex-active-limit", "codex_other".parse().unwrap());
        let failure = |headers| {
            crate::upstream::http_failure(
                axum::http::StatusCode::TOO_MANY_REQUESTS,
                Some(body),
                headers,
                None,
            )
        };
        let lease = ops.acquire_client(id, &access).await.unwrap();
        lease
            .complete::<()>(Err(failure(Some(&headers))))
            .unwrap_err();
        assert!(ops.requested_quota_refreshes().is_empty());
        assert_eq!(ops.quota(id).unwrap()["blocked"], false);
        let lease = ops.acquire_client(id, &access).await.unwrap();
        // Stop the automatic read at the same semaphore used by manual reads.
        let permits = state.quota_refreshes.permits.acquire_many(2).await.unwrap();
        start(&state);
        lease.complete::<()>(Err(failure(None))).unwrap_err();
        assert_eq!(ops.requested_quota_refreshes(), vec![id]);
        assert_eq!(ops.quota(id).unwrap()["blocked"], true);
        let slot = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if let Some(slot) = state.quota_refreshes.slots.lock().await.get(&id).cloned()
                    && slot.try_lock().is_err()
                {
                    break slot;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(ops.snapshot()["active"], 0);
        // The native notification satisfies the pending read before it can launch a backend.
        ops.publish_quota(
            id,
            &provider,
            "identity".into(),
            crate::operations::quota::normalize(
                &json!({"rateLimits":{"primary":{"usedPercent":5}}}),
            ),
        )
        .unwrap();
        drop(permits);
        assert_eq!(*slot.lock().await, 0);
        assert!(ops.requested_quota_refreshes().is_empty());
        assert_eq!(ops.quota(id).unwrap()["blocked"], true);
        state.shutdown.cancel();
        state.tasks.close();
        state.tasks.wait().await;
        assert_eq!(state.quota_refreshes.permits.available_permits(), 2);
    }

    #[tokio::test]
    async fn disconnect_does_not_abandon_quota_work_or_duplicate_the_next_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let state = AdminState::new_with_network(4317, dir.path().join("accounts"), None, vec![])
            .await
            .unwrap();
        let account = state
            .profiles
            .create_native_config("fixture")
            .await
            .unwrap();
        let id = account.id;
        let ops = &state.operations;
        ops.register_accounts(&[(id, account.name)]).unwrap();
        // A non-ChatGPT route publishes an unsupported reading without network or a process.
        let provider = serde_json::from_value(json!({"id":"test","model":"m","baseUrl":"http://127.0.0.1:9/v1","auth":"none","forwardHeaders":[],"requiredHeaders":[],"mcpServers":[]})).unwrap();
        ops.set_inference_route(
            id,
            ops.snapshot()["revision"].as_u64().unwrap(),
            Some(provider),
        )
        .unwrap();
        let permits = state.quota_refreshes.permits.acquire_many(2).await.unwrap();
        let request = tokio::spawn(refresh(State(state.clone()), Path(id)));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if state
                    .quota_refreshes
                    .slots
                    .lock()
                    .await
                    .get(&id)
                    .is_some_and(|slot| slot.try_lock().is_err())
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        assert!(ops.last_quota_attempt(id).is_none());
        drop(permits);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while ops.last_quota_attempt(id).is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        // Routine quota checks intentionally have no request journal entry.
        // A follow-up during the cooldown must finish even with no free slots.
        let permits = state.quota_refreshes.permits.acquire_many(2).await.unwrap();
        let attempt = ops.last_quota_attempt(id).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), refresh_one(&state, id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ops.last_quota_attempt(id), Some(attempt));
        assert_eq!(ops.quota(id).unwrap()["status"], "unsupported");
        drop(permits);
        assert_eq!(state.quota_refreshes.permits.available_permits(), 2);
    }

    #[test]
    fn quota_refresh_uses_five_minutes_when_active_and_fifteen_when_idle() {
        let last = 10_000_000;
        let quota = json!({"lastAttemptAt": last});
        assert!(!refresh_due(&quota, last + ACTIVE_REFRESH_MS - 1, || true));
        assert!(refresh_due(&quota, last + ACTIVE_REFRESH_MS, || true));
        assert!(!refresh_due(&quota, last + ACTIVE_REFRESH_MS, || false));
        assert!(!refresh_due(&quota, last + IDLE_REFRESH_MS - 1, || false));
        assert!(refresh_due(&quota, last + IDLE_REFRESH_MS, || false));
    }

    #[test]
    fn quota_refresh_preserves_initial_read_and_recovery_checks() {
        let last = 10_000_000;
        assert!(refresh_due(&json!({}), last, || false));
        let mut quota = json!({"lastAttemptAt":last,"blocked":true,"retryAt":last+30_000});
        assert!(!refresh_due(&quota, last + 29_999, || false));
        assert!(refresh_due(&quota, last + 30_000, || false));
        quota["retryAt"] = json!(last + 60_000);
        assert!(!refresh_due(&quota, last + 30_000, || false));
        for flag in ["refreshRequested", "confirming"] {
            let mut pending = json!({"blocked":true,"lastAttemptAt":last,"status":"supported"});
            pending[flag] = json!(true);
            assert!(!refresh_due(&pending, last + 29_999, || false));
            assert!(refresh_due(&pending, last + 30_000, || false));
        }
    }

    #[test]
    fn transient_quota_failures_retry_before_the_normal_idle_interval() {
        let last = 10_000_000;
        for code in ["RPC_TIMEOUT", "QUOTA_TIMEOUT", "RPC_CLOSED"] {
            let quota = json!({"lastAttemptAt":last,"status":"error","errorCode":code});
            assert!(!refresh_due(&quota, last + TRANSIENT_RETRY_MS - 1, || {
                false
            }));
            assert!(refresh_due(&quota, last + TRANSIENT_RETRY_MS, || false));
        }
        let pending = json!({"lastAttemptAt":last,"status":"retrying","errorCode":"RPC_REMOTE"});
        assert!(!refresh_due(
            &pending,
            last + TRANSIENT_RETRY_MS - 1,
            || true
        ));
        assert!(refresh_due(&pending, last + TRANSIENT_RETRY_MS, || false));
        for code in [
            "OAUTH_NOT_SIGNED_IN",
            "OAUTH_TOKEN_EXPIRED",
            "ROUTE_CHANGED",
            "RPC_REMOTE",
        ] {
            let quota = json!({"lastAttemptAt":last,"status":"error","errorCode":code});
            assert!(!refresh_due(&quota, last + TRANSIENT_RETRY_MS, || false));
        }
        let recovered = json!({"lastAttemptAt":last,"status":"supported","errorCode":null});
        assert!(!refresh_due(&recovered, last + TRANSIENT_RETRY_MS, || {
            false
        }));
    }
}

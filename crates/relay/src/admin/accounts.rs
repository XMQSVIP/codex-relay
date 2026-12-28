//! Account creation/deletion, worker controls and credential management.

use super::{AdminState, RevisionInput};
use crate::error::{Error, Result};
use crate::operations::Lease;
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct NewAccount {
    #[serde(default)]
    name: String,
    #[serde(default)]
    note: String,
    #[serde(default)]
    auto_name: bool,
    source: Option<String>,
    upstream: Option<crate::upstream::Input>,
    #[serde(default)]
    native_config: bool,
}
pub(super) async fn create_account(
    State(state): State<Arc<AdminState>>,
    Json(input): Json<NewAccount>,
) -> Result<(StatusCode, Json<Value>)> {
    let _setup = state.account_setup.lock().await;
    let source = if input.source.as_deref() == Some("siwc") {
        "siwc"
    } else if input.source.as_deref() == Some("api-key") {
        "api-key"
    } else if input.native_config {
        "native-config"
    } else {
        "isolated"
    };
    crate::profiles::validate_labels(
        if !input.note.trim().is_empty() {
            input.note.trim()
        } else if input.auto_name && input.name.trim().is_empty() {
            "未命名账户"
        } else {
            &input.name
        },
        &input.note,
        input.auto_name,
        source,
    )?;
    let profile = if input.source.as_deref() == Some("api-key") {
        if input.native_config {
            return Err(Error::new(
                "INVALID_INPUT",
                "API Key 与本机配置不能同时指定。",
            ));
        }
        let config = input
            .upstream
            .ok_or_else(|| Error::new("INVALID_INPUT", "缺少上游配置。"))?
            .validate(None)?;
        state.check_route_loop(&config.base_url).await?;
        state
            .profiles
            .create_upstream(&input.name, config, &input.note)
            .await?
    } else if source == "siwc" && !input.native_config && input.upstream.is_none() {
        state.profiles.require_private_siwc()?;
        state
            .profiles
            .create_configured(&input.name, source, None, &input.note, false)
            .await?
    } else if input.source.is_some() || input.upstream.is_some() {
        return Err(Error::new("INVALID_INPUT", "账户来源或上游配置无效。"));
    } else if input.native_config {
        state
            .profiles
            .create_configured(&input.name, "native-config", None, &input.note, false)
            .await?
    } else {
        state
            .profiles
            .create_configured(&input.name, "isolated", None, &input.note, input.auto_name)
            .await?
    };
    state
        .operations
        .register_accounts(&[(profile.id, profile.name.clone())])?;
    if matches!(profile.source.as_str(), "api-key" | "siwc") {
        let revision = state.operations.snapshot()["revision"].as_u64().unwrap();
        state
            .operations
            .set_account_activation(profile.id, revision, false, None)?;
    }
    Ok((StatusCode::CREATED, Json(serde_json::to_value(profile)?)))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct MetadataInput {
    metadata_revision: u64,
    note: String,
}
pub(super) async fn update_metadata(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<uuid::Uuid>,
    Json(input): Json<MetadataInput>,
) -> Result<Json<Value>> {
    let _setup = state.account_setup.edit(id).await;
    let profile = state
        .profiles
        .update_metadata(id, input.metadata_revision, &input.note)
        .await?;
    Ok(Json(serde_json::to_value(profile)?))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct UpstreamUpdate {
    revision: u64,
    #[serde(flatten)]
    upstream: crate::upstream::Input,
}
pub(super) async fn update_upstream(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<uuid::Uuid>,
    Json(input): Json<UpstreamUpdate>,
) -> Result<Json<Value>> {
    let _setup = state.account_setup.edit(id).await;
    let old_route = state.operations.activation_provider(id, input.revision)?;
    let config = state.profiles.validate_upstream(id, input.upstream).await?;
    let previous = state.profiles.upstream(id).await?;
    if config == previous {
        return Ok(Json(config.view()));
    }
    state.operations.require_account_idle(id)?;
    state.check_route_loop(&config.base_url).await?;
    // The maintenance lease prevents admission while disk and route identity change.
    let lease = state
        .operations
        .begin_account_maintenance(id, "management", "upstream_update")?;
    state.profiles.write_upstream(id, &config).await?;
    lease.complete(Ok(()))?;
    if let Err(error) = state.operations.set_inference_route(
        id,
        input.revision,
        old_route.map(|_| config.provider()),
    ) {
        state.profiles.write_upstream(id, &previous).await?;
        return Err(error);
    }
    state.upstream_connections.invalidate(id).await;
    state.responses.invalidate_account(id);
    Ok(Json(config.view()))
}
pub(super) async fn delete_account(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<uuid::Uuid>,
    Json(input): Json<RevisionInput>,
) -> Result<Json<Value>> {
    let _setup = state.account_setup.edit(id).await;
    state.operations.begin_account_delete(id, input.revision)?;
    finish_delete(&state, id).await?;
    Ok(Json(json!({"ok":true})))
}

// All callers have already persisted the deletion intent under the account setup lock.
pub(super) async fn finish_delete(state: &AdminState, id: uuid::Uuid) -> Result<()> {
    state.upstream_connections.invalidate(id).await;
    state.responses.invalidate_account(id);
    state.profiles.delete(id).await?;
    state.operations.finish_account_delete(id)
}
pub(super) async fn start_account(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<uuid::Uuid>,
) -> Result<Json<Value>> {
    let _setup = state.account_setup.edit(id).await;
    let lease = state.account_lease_now(id, "management", "start")?;
    if lease.complete(state.profiles.start_if_needed(id).await)? {
        state.operations.trace_account_ready(id, true);
    }
    Ok(Json(json!({"ok":true})))
}
pub(super) async fn stop_account(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<uuid::Uuid>,
) -> Result<Json<Value>> {
    let _setup = state.account_setup.edit(id).await;
    state.operations.cancel_proxy_restart(id);
    // Cleanup remains available even when a group is paused or its quota is full.
    let lease = maintenance_lease(&state, id, "stop")?;
    let result = state.profiles.stop(id).await;
    if result.is_ok() {
        state.operations.trace_account_stopped(id);
    }
    maintenance_result(lease, result)
}
pub(super) async fn restart_account(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<uuid::Uuid>,
) -> Result<Json<Value>> {
    let _setup = state.account_setup.edit(id).await;
    state.profiles.require_no_login(id)?;
    if state.operations.proxy_blocked(id) {
        return Err(Error::new("BUSY", "请在账户代理设置中重试切换。"));
    }
    let lease = maintenance_lease(&state, id, "restart")?;
    let result = async {
        state.profiles.stop(id).await?;
        state.operations.trace_account_stopped(id);
        state.profiles.start(id).await
    }
    .await;
    let response = maintenance_result(lease, result)?;
    state.operations.trace_account_ready(id, false);
    Ok(response)
}
fn maintenance_lease(state: &AdminState, id: uuid::Uuid, action: &str) -> Result<Option<Lease>> {
    match state
        .operations
        .begin(Some(id), None, "management", action, false)
    {
        Ok(lease) => Ok(Some(lease)),
        Err(error) if error.code == "OPERATIONS_STORAGE" => Ok(None),
        Err(error) => Err(error),
    }
}
fn maintenance_result(lease: Option<Lease>, result: Result<()>) -> Result<Json<Value>> {
    let succeeded = result.is_ok();
    let operation_error = result.as_ref().err().cloned();
    let recorded = if let Some(lease) = lease {
        match lease.complete(result) {
            Ok(()) => true,
            Err(error) if succeeded && error.code == "OPERATIONS_STORAGE" => false,
            Err(error) => return Err(operation_error.unwrap_or(error)),
        }
    } else {
        result?;
        false
    };
    Ok(Json(
        json!({"ok":true,"recorded":recorded,"warning":if recorded {None} else {Some("操作已完成，但统计存储异常，本次结果未能可靠记录。")}}),
    ))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Login {
    kind: String,
}
pub(super) async fn login_account(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<uuid::Uuid>,
    Json(input): Json<Login>,
) -> Result<Json<Value>> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    state.tasks.clone().spawn(async move {
        let result = async {
            let _setup = state.account_setup.edit(id).await;
            state.profiles.check_login_start(id, &input.kind).await?;
            state.operations.require_account_idle(id)?;
            let lease = state
                .operations
                .begin_account_maintenance(id, "management", "login")?;
            let result = async {
                lease.invalidate_credentials()?;
                state.operations.cancel_proxy_restart(id);
                if let Some((_, cancel)) = state.account_stops.lock().unwrap().remove(&id) {
                    cancel.cancel();
                }
                state.profiles.login(id, &input.kind).await
            }
            .await;
            Ok(Json(lease.complete(result)?))
        }
        .await;
        let _ = tx.send(result);
    });
    rx.await
        .map_err(|_| Error::new("LOGIN_START_FAILED", "登录启动中断，请刷新状态后重试。"))?
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct CancelLogin {
    login_id: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct LoginQuery {
    login_id: Option<String>,
}
pub(super) async fn login_status(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<uuid::Uuid>,
    Query(query): Query<LoginQuery>,
) -> Result<Json<Value>> {
    Ok(Json(
        state
            .profiles
            .login_status(id, query.login_id.as_deref())
            .await?,
    ))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct LoginCallback {
    login_id: String,
    callback_url: String,
}
pub(super) async fn login_callback(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<uuid::Uuid>,
    Json(input): Json<LoginCallback>,
) -> Result<(StatusCode, Json<Value>)> {
    Ok((
        StatusCode::ACCEPTED,
        Json(
            state
                .profiles
                .submit_login_callback(id, &input.login_id, &input.callback_url)
                .await?,
        ),
    ))
}
pub(super) async fn cancel_login(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<uuid::Uuid>,
    Json(input): Json<CancelLogin>,
) -> Result<Json<Value>> {
    let _setup = state.account_setup.edit(id).await;
    let lease = maintenance_lease(&state, id, "cancel_login")?;
    let result = state.profiles.cancel_login(id, &input.login_id).await;
    maintenance_result(lease, result)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct Credential {
    access_token: Option<String>,
    refresh_token: Option<String>,
    account_id: Option<String>,
    document: Option<Value>,
}
pub(super) async fn import_token(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<uuid::Uuid>,
    Json(input): Json<Credential>,
) -> Result<Json<Value>> {
    let _setup = state.account_setup.edit(id).await;
    require_oauth_profile(&state, id).await?;
    state.profiles.require_no_login(id)?;
    let document = match (
        input.document,
        input.access_token,
        input.refresh_token,
        input.account_id,
    ) {
        (Some(document), None, None, None) => document,
        (None, Some(token), None, account) => json!({"accessToken":token,"accountId":account}),
        (None, None, Some(token), account) => json!({"refreshToken":token,"accountId":account}),
        _ => {
            return Err(Error::new(
                "INVALID_INPUT",
                "请选择凭据文件、Access Token 或 Refresh Token 导入。",
            ));
        }
    };
    state.operations.require_account_idle(id)?;
    let lease =
        state
            .operations
            .begin_account_maintenance(id, "management", "import_credentials")?;
    let result = async {
        // Reserve the account before consuming RT, but keep its route/files on exchange failure.
        let document = crate::oauth::prepare_import(&document, &state.operations.account_proxy(id))
            .await?
            .native_document();
        lease.invalidate_credentials()?;
        state.profiles.import_credentials(id, document).await
    }
    .await;
    Ok(Json(lease.complete(result)?))
}
pub(super) async fn link_desktop_credentials(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<uuid::Uuid>,
) -> Result<Json<Value>> {
    let _setup = state.account_setup.edit(id).await;
    require_oauth_profile(&state, id).await?;
    state.profiles.require_no_login(id)?;
    let lease = state.account_lease_now(id, "management", "link_desktop_credentials")?;
    let result = async {
        lease.invalidate_credentials()?;
        state.profiles.link_desktop(id).await
    }
    .await;
    Ok(Json(lease.complete(result)?))
}
pub(super) async fn logout_credentials(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<uuid::Uuid>,
    input: Option<Json<RevisionInput>>,
) -> Result<Json<Value>> {
    exit_account(state, id, input.map(|Json(body)| body.revision), false).await
}
pub(super) async fn logout_account(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<uuid::Uuid>,
    Json(input): Json<RevisionInput>,
) -> Result<Json<Value>> {
    exit_account(state, id, Some(input.revision), true).await
}

async fn exit_account(
    state: Arc<AdminState>,
    id: uuid::Uuid,
    revision: Option<u64>,
    revoke: bool,
) -> Result<Json<Value>> {
    use crate::profiles::RemoteLogout;
    // A browser disconnect must not interrupt cleanup after revocation starts.
    state
        .tasks
        .clone()
        .spawn(async move {
            let _setup = state.account_setup.edit(id).await;
            state.profiles.require_no_login(id)?;
            state.operations.require_account_idle(id)?;
            let siwc = state.profiles.is_siwc(id).await?;
            let mut upstream = None;
            if !revoke && state.profiles.is_api_key(id).await? {
                if revision.is_none() {
                    return Err(Error::new(
                        "INVALID_INPUT",
                        "清除上游密钥需要当前配置版本。",
                    ));
                }
                let mut config = state.profiles.upstream(id).await?;
                config.clear_api_key();
                upstream = Some(config);
            } else if !revoke {
                require_oauth_profile(&state, id).await?;
            } else if siwc {
                state.profiles.require_siwc_session(id).await?;
            } else {
                state.profiles.check_native_logout(id).await?;
            }
            let action = if revoke {
                "logout_account"
            } else {
                "logout_credentials"
            };
            let lease = maintenance_lease(&state, id, action)?;
            let mut remote = RemoteLogout::NotRequested;
            let result = async {
                state
                    .operations
                    .invalidate_for_logout(id, lease.as_ref(), revision)?;
                state.operations.cancel_proxy_restart(id);
                state.responses.invalidate_account(id);
                if let Some(config) = upstream {
                    state.upstream_connections.invalidate(id).await;
                    state.profiles.write_upstream(id, &config).await?;
                } else if !revoke {
                    state.profiles.logout_credentials(id).await?;
                } else if siwc {
                    remote = state.profiles.siwc_logout(id).await?;
                } else {
                    remote = state.profiles.logout_native(id).await?;
                }
                Ok(())
            }
            .await;
            let Json(mut response) = maintenance_result(lease, result)?;
            response["remote"] = json!(remote);
            Ok(Json(response))
        })
        .await
        .map_err(|_| Error::new("SERVICE_SHUTDOWN", "账户退出中断，请刷新后检查登录状态。"))?
}
async fn require_oauth_profile(state: &AdminState, id: uuid::Uuid) -> Result<()> {
    if !state.profiles.is_oauth(id).await? {
        return Err(Error::new(
            "INVALID_INPUT",
            "此操作仅适用于独立 OAuth 账户。",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;

    #[tokio::test]
    async fn rejected_login_and_desktop_link_preserve_the_existing_route() {
        let directory = tempfile::tempdir().unwrap();
        let state =
            AdminState::new_with_network(4317, directory.path().join("accounts"), None, vec![])
                .await
                .unwrap();
        let busy = state.profiles.create("busy account").await.unwrap();
        let target = state.profiles.create("configured account").await.unwrap();
        state
            .operations
            .register_accounts(&[(busy.id, busy.name), (target.id, target.name)])
            .unwrap();
        let revision = || state.operations.snapshot()["revision"].as_u64().unwrap();
        let provider = serde_json::from_value(json!({"id":"fixture","model":"test-model","baseUrl":"http://127.0.0.1:9/v1","auth":"none","forwardHeaders":[],"requiredHeaders":[],"mcpServers":[]})).unwrap();
        state
            .operations
            .set_inference_route(target.id, revision(), Some(provider))
            .unwrap();
        state.operations.set_global(revision(), 1).unwrap();
        let active = state
            .operations
            .begin(Some(busy.id), None, "inference", "busy fixture", true)
            .unwrap();
        let original = state.operations.configured_provider(target.id);
        let original_revision = revision();
        assert_eq!(
            link_desktop_credentials(State(state.clone()), Path(target.id))
                .await
                .unwrap_err()
                .code,
            "CONCURRENCY_LIMIT"
        );
        assert_eq!(state.operations.configured_provider(target.id), original);
        assert_eq!(revision(), original_revision);
        assert_eq!(
            login_account(
                State(state.clone()),
                Path(target.id),
                Json(Login {
                    kind: "chatgptDeviceCode".into()
                })
            )
            .await
            .unwrap_err()
            .code,
            "CONCURRENCY_LIMIT"
        );
        assert_eq!(state.operations.configured_provider(target.id), original);
        assert_eq!(revision(), original_revision);
        drop(active);
        assert_eq!(state.operations.snapshot()["active"], 0);
        assert_eq!(state.operations.snapshot()["queued"], 0);
    }

    #[tokio::test]
    async fn saturated_start_does_not_hold_setup_and_block_account_stop() {
        for same_account in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let state =
                AdminState::new_with_network(4317, directory.path().join("accounts"), None, vec![])
                    .await
                    .unwrap();
            let busy = state.profiles.create("busy account").await.unwrap();
            let starting = state.profiles.create("starting account").await.unwrap();
            state
                .operations
                .register_accounts(&[(busy.id, busy.name), (starting.id, starting.name)])
                .unwrap();
            let revision = || state.operations.snapshot()["revision"].as_u64().unwrap();
            state.operations.set_global(revision(), 1).unwrap();
            state.operations.set_queue(revision(), 64, 300).unwrap();
            let active = state
                .operations
                .begin(Some(busy.id), None, "inference", "busy fixture", true)
                .unwrap();
            let cancel = tokio_util::sync::CancellationToken::new();
            let registration = state
                .profiles
                .register_inference(busy.id, cancel.clone())
                .unwrap();
            let target = if same_account { busy.id } else { starting.id };
            let result = start_account(State(state.clone()), Path(target))
                .now_or_never()
                .expect("maintenance must not wait for capacity while holding the setup lock");
            assert_eq!(result.unwrap_err().code, "CONCURRENCY_LIMIT");
            assert_eq!(state.operations.snapshot()["queued"], 0);
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                stop_account(State(state.clone()), Path(busy.id)),
            )
            .await
            .expect("account stop must remain available")
            .unwrap();
            assert!(cancel.is_cancelled());
            drop((active, registration));
            assert_eq!(state.operations.snapshot()["active"], 0);
        }
    }

    #[tokio::test]
    async fn start_waiting_for_setup_does_not_block_the_setup_owners_account_lease() {
        let directory = tempfile::tempdir().unwrap();
        let state =
            AdminState::new_with_network(4317, directory.path().join("accounts"), None, vec![])
                .await
                .unwrap();
        let account = state.profiles.create("lock order fixture").await.unwrap();
        state
            .operations
            .register_accounts(&[(account.id, account.name)])
            .unwrap();

        // Pause a capability check after it takes setup, then let start reach
        // its first wait. The setup owner must still be able to reserve the account.
        let setup = state.account_setup.lock().await;
        let mut starting = Box::pin(start_account(State(state.clone()), Path(account.id)));
        assert!(starting.as_mut().now_or_never().is_none());
        let lease = state
            .account_lease(account.id, "diagnostic", "verify_feature")
            .now_or_never()
            .expect("start must not hold an account lease while waiting for setup")
            .unwrap();
        lease.complete(Ok(())).unwrap();

        // Cancel before releasing setup, so this regression never starts a native process.
        drop(starting);
        drop(setup);
        assert_eq!(state.operations.snapshot()["active"], 0);
        assert_eq!(state.operations.snapshot()["queued"], 0);
    }
}

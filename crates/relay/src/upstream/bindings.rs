//! Only ownership and routing metadata are durable; upstream response content is not.
use crate::{
    error::{Error, Result},
    operations::{ClientAccess, Operations},
    provider::Provider,
};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Binding {
    pub account: Uuid,
    pub model: String,
    pub provider: Provider,
    pub websocket: bool,
    // Only background jobs need to reconcile a later terminal lookup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_request: Option<Uuid>,
    #[serde(default)]
    pub native_tools: bool,
    // The worker can expire before the route. Keep only a digest of normalized
    // search settings and the output budget, never the query or its results.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_options: Option<String>,
}
fn storage(_: rusqlite::Error) -> Error {
    Error::new("RESPONSE_STORAGE", "上游响应绑定存储失败。")
}
pub(super) fn lookup(ops: &Operations, access: &ClientAccess, id: &str) -> Result<Option<Binding>> {
    lookup_scoped(ops, access, id, "upstream")
}
fn lookup_scoped(
    ops: &Operations,
    access: &ClientAccess,
    id: &str,
    scope: &str,
) -> Result<Option<Binding>> {
    Ok(lookup_route(ops, access, id, scope)?.map(|(_, binding)| binding))
}
pub(super) fn lookup_route(
    ops: &Operations,
    access: &ClientAccess,
    id: &str,
    prefix: &str,
) -> Result<Option<(Uuid, Binding)>> {
    ops.with_response_owner(access, |db| {
        let mut statement = db
            .prepare_cached(
                "SELECT binding FROM response_affinities WHERE owner=?1 AND group_id=?2
             AND fingerprint=?3 AND expires>?4",
            )
            .map_err(storage)?;
        let mut found = None;
        let owner = access.key_id.to_string();
        let fingerprint = format!("{prefix}:{id}");
        let now = crate::now_ms() as i64;
        for scope in access.scopes() {
            let text: Option<String> = statement
                .query_row(
                    params![owner, scope.group_id.to_string(), fingerprint, now],
                    |r| r.get(0),
                )
                .optional()
                .map_err(storage)?;
            let Some(text) = text else {
                continue;
            };
            let binding: Binding = serde_json::from_str(&text)?;
            if !scope.allows_here(&binding.model) {
                return Err(Error::new(
                    "MODEL_NOT_ALLOWED",
                    "此密钥未授权该响应的模型。",
                ));
            }
            if found.is_some() {
                return Err(Error::new(
                    "RESPONSE_CHAIN_MISMATCH",
                    "多个分组使用了相同响应标识，请开始新会话。",
                ));
            }
            found = Some((scope.group_id, binding));
        }
        Ok(found)
    })
}

// Only the initial routing decision counts. GET, DELETE and the pre-send
// ownership check all use lookup_route directly or through lookup_scoped.
pub(super) fn continuation_route(
    ops: &Operations,
    access: &ClientAccess,
    id: &str,
    prefix: &'static str,
) -> Result<Option<(Uuid, Binding)>> {
    let route = lookup_route(ops, access, id, prefix)?;
    if crate::service_log::debug_enabled() {
        crate::service_log::debug(format_args!(
            "{}",
            serde_json::json!({"event":"response_binding_id_lookup", "kind":prefix, "matched":route.is_some()})
        ));
    }
    Ok(route)
}

pub(super) fn save(
    ops: &Operations,
    access: &ClientAccess,
    id: &str,
    binding: &Binding,
) -> Result<()> {
    save_scoped(ops, access, id, binding, "upstream")
}
fn save_scoped(
    ops: &Operations,
    access: &ClientAccess,
    id: &str,
    binding: &Binding,
    scope: &str,
) -> Result<()> {
    if id.is_empty()
        || id.len() > 512
        || matches!(id, "." | "..")
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._:-".contains(&c))
    {
        return Err(Error::new(
            if scope == "upstream" {
                "RESPONSE_ID_UNSUPPORTED"
            } else {
                "UPSTREAM_INVALID_RESPONSE"
            },
            "上游响应标识无法用于本地续接。",
        ));
    }
    let owner = access.key_id.to_string();
    let group = access.group_id.to_string();
    let fingerprint = format!("{scope}:{id}");
    let serialized = serde_json::to_string(binding)?;
    let budget = std::env::var("BRIDGE_RESPONSE_BINDING_BYTES")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(1024 * 1024 * 1024);
    ops.with_response_owner(access, |db| {
        let tx=db.transaction().map_err(storage)?;
        let now=crate::now_ms() as i64;
        let expires = now + Operations::RESPONSE_BINDING_TTL_MS;
        let existing:Option<(String, i64)>=tx.query_row(
            "SELECT binding,expires FROM response_affinities WHERE owner=?1 AND group_id=?2 AND fingerprint=?3 AND expires>?4",
            params![owner,group,fingerprint,now],|r|Ok((r.get(0)?, r.get(1)?))).optional().map_err(storage)?;
        if let Some((existing, previous_expiry))=existing {
            // A changed pending job, transport or provider must still be published immediately.
            if existing == serialized && previous_expiry > expires - Operations::BINDING_RENEW_INTERVAL_MS && previous_expiry <= expires {
                return Ok(());
            }
            let old:Binding=serde_json::from_str(&existing)?;
            let search_changed = scope == "search" && (old.native_tools != binding.native_tools
                || (old.search_options.is_some() && old.search_options != binding.search_options));
            if old.account!=binding.account || old.model!=binding.model || !old.provider.same_route(&binding.provider) || search_changed {
                return Err(Error::new("RESPONSE_CHAIN_MISMATCH","上游返回了已属于其他账户或配置的响应标识。"));
            }
        }
        tx.execute("INSERT INTO response_affinities(owner,group_id,model,fingerprint,account,binding,expires)
            VALUES(?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(owner,group_id,model,fingerprint)
            DO UPDATE SET binding=excluded.binding,account=excluded.account,expires=excluded.expires",
            params![owner,group,binding.model,fingerprint,binding.account.to_string(),serialized,expires]).map_err(storage)?;
        if Operations::binding_budget_exceeded(&tx,budget,now).map_err(storage)? {
            return Err(Error::new("RESPONSE_STORAGE_FULL","账户绑定存储容量已满。"));
        }
        tx.commit().map_err(storage)
    })
}
pub(crate) fn search_account(
    ops: &Operations,
    access: &ClientAccess,
    id: &str,
    model: &str,
) -> Result<Option<(Uuid, Uuid)>> {
    let binding = continuation_route(ops, access, id, "search")?;
    if let Some((group, binding)) = &binding {
        if binding.model != model {
            return Err(Error::new(
                "RESPONSE_CHAIN_MISMATCH",
                "更换搜索模型须使用新的搜索会话 ID。",
            ));
        }
        ops.check_inference_route(
            binding.account,
            &access.clone().narrow(*group),
            &binding.provider,
            model,
        )?;
    }
    Ok(binding.map(|(group, b)| (group, b.account)))
}
pub(crate) fn bind_search(
    ops: &Operations,
    access: &ClientAccess,
    id: &str,
    account: Uuid,
    model: &str,
    provider: &Provider,
    search_options: Option<String>,
) -> Result<()> {
    // 首次发送前原子绑定；并发首请求选中不同账号时拒绝后者，避免污染搜索引用。
    // 独立前缀与 Key/分组隔离，既不存查询内容，也不会与 Responses ID 冲突。
    save_scoped(
        ops,
        access,
        id,
        &Binding {
            pending_request: None,
            account,
            model: model.into(),
            provider: provider.clone(),
            websocket: false,
            native_tools: search_options.is_some(),
            search_options,
        },
        "search",
    )
}
pub(crate) fn search_native_mode(
    ops: &Operations,
    access: &ClientAccess,
    id: &str,
) -> Result<Option<bool>> {
    Ok(lookup_scoped(ops, access, id, "search")?.map(|b| b.native_tools))
}
pub(crate) fn check_native_search(
    ops: &Operations,
    access: &ClientAccess,
    id: &str,
    options: &str,
) -> Result<bool> {
    let Some(binding) = lookup_scoped(ops, access, id, "search")? else {
        return Ok(false);
    };
    if !binding.native_tools {
        return Err(Error::new(
            "RESPONSE_CHAIN_MISMATCH",
            "搜索会话已绑定直连路径。",
        ));
    }
    if binding
        .search_options
        .as_deref()
        .is_some_and(|s| s != options)
    {
        return Err(Error::new(
            "SEARCH_SESSION_EXPIRED",
            "搜索设置或输出预算已变化，请使用新的搜索 id。",
        ));
    }
    Ok(true)
}
// A GET can observe completion, but it never generates tokens of its own.
// Re-read the binding under the same authorization/transaction boundary as
// the conditional update. Concurrent polls can only settle the original once.
pub(super) fn reconcile_background(
    ops: &Operations,
    access: &ClientAccess,
    id: &str,
    route: &Binding,
    response: &Value,
) -> Result<()> {
    if response["id"].as_str() != Some(id) {
        return Ok(());
    }
    let (status, outcome, error) = match response["status"].as_str() {
        Some("completed") if response["error"].is_null() => ("succeeded", "completed", None),
        Some("failed") => (
            "failed",
            "failed",
            Some(super::transport::response_error(axum::http::StatusCode::OK, response).code),
        ),
        Some("incomplete") => ("failed", "failed", Some("UPSTREAM_INCOMPLETE".into())),
        Some("cancelled") => ("cancelled", "cancelled", Some("REQUEST_CANCELLED".into())),
        _ => return Ok(()),
    };
    let summary = super::summary(response, None);
    let usage = summary.usage.as_ref();
    let owner = access.key_id.to_string();
    let group = access.group_id.to_string();
    let account = route.account.to_string();
    let fingerprint = format!("upstream:{id}");
    ops.with_response_access(access, &route.model, |tx| {
        // Recheck the binding under the journal lock. In-flight polls may
        // outlive deletion, a replacement binding, or another successful poll.
        let text: Option<String> = tx
            .query_row(
                "SELECT binding FROM response_affinities WHERE owner=?1 AND group_id=?2
                 AND fingerprint=?3 AND account=?4 AND model=?5 AND expires>?6",
                params![owner, group, fingerprint, account, route.model, crate::now_ms() as i64],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage)?;
        let Some(text) = text else { return Ok(()) };
        let mut binding: Binding = serde_json::from_str(&text)?;
        let Some(original) = binding.pending_request.take() else { return Ok(()) };
        if Some(original) != route.pending_request || !binding.provider.same_route(&route.provider) {
            return Ok(());
        }
        // Some providers publish the terminal status before token accounting.
        // A later lookup may fill missing usage for that exact outcome only.
        let updated = tx.execute(
            "UPDATE requests SET status=?1,model_outcome=?2,error_code=?3,failure_stage=?4,
             input_tokens=?5,output_tokens=?6,cached_input_tokens=?7,reasoning_output_tokens=?15,
             response_model=COALESCE(?8,response_model),response_service_tier=COALESCE(?9,response_service_tier)
             WHERE id=?10 AND key_id=?11 AND account_id=?12 AND group_id=?13 AND model=?14
             AND kind='inference' AND (model_outcome IN ('queued','in_progress')
                 OR (model_outcome=?2 AND status=?1 AND error_code IS ?3
                     AND input_tokens IS NULL AND output_tokens IS NULL AND ?5 IS NOT NULL))",
            params![
                status, outcome, error, error.as_deref().map(crate::execution::failure_stage),
                usage.map(|u| u.input_tokens as i64), usage.map(|u| u.output_tokens as i64),
                usage.and_then(|u| u.cached_input_tokens).map(|n| n as i64),
                summary.response_model, summary.response_service_tier,
                original.to_string(), owner, account, group, route.model,
                usage.and_then(|u| u.reasoning_output_tokens).map(|n| n as i64),
            ],
        ).map_err(storage)?;
        if updated == 1 && usage.is_some() {
            tx.execute(
                "UPDATE response_affinities SET binding=?1 WHERE owner=?2 AND group_id=?3
                 AND fingerprint=?4 AND account=?5 AND model=?6",
                params![serde_json::to_string(&binding)?, owner, group, fingerprint, account, route.model],
            ).map_err(storage)?;
        }
        Ok(())
    })
}
pub(super) fn delete(ops: &Operations, access: &ClientAccess, id: &str) -> Result<()> {
    ops.with_response_db(|db| {
        db.execute(
            "DELETE FROM response_affinities WHERE owner=?1 AND group_id=?2 AND fingerprint=?3",
            params![
                access.key_id.to_string(),
                access.group_id.to_string(),
                format!("upstream:{id}")
            ],
        )
        .map_err(storage)?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn default_model_changes_preserve_response_and_search_binding_ownership() {
        let root = tempfile::tempdir().unwrap();
        let ops = Operations::open(root.path()).unwrap();
        let key = ops
            .create_api_key(
                serde_json::from_value(json!({
                    "name":"binding owner", "groupIds":[crate::operations::DEFAULT_GROUP]
                }))
                .unwrap(),
            )
            .unwrap();
        let access = ops.authenticate_api_key(&key.secret).unwrap();
        let provider: Provider = serde_json::from_value(json!({
            "id":"fixture", "model":"native-default", "baseUrl":"http://127.0.0.1:9/v1",
            "auth":"none", "forwardHeaders":[], "requiredHeaders":[], "mcpServers":[]
        }))
        .unwrap();
        for scope in ["upstream", "search"] {
            let mut binding = Binding {
                pending_request: None,
                account: Uuid::new_v4(),
                model: "requested-model".into(),
                provider: provider.clone(),
                websocket: false,
                native_tools: false,
                search_options: None,
            };
            let started = crate::now_ms() as i64;
            save_scoped(&ops, &access, "same-response", &binding, scope).unwrap();
            let expires: i64 = ops
                .with_response_db(|db| {
                    db.query_row(
                        "SELECT expires FROM response_affinities WHERE fingerprint=?1",
                        [format!("{scope}:same-response")],
                        |row| row.get(0),
                    )
                    .map_err(storage)
                })
                .unwrap();
            let ttl = 15 * 86_400_000_i64;
            assert!((started + ttl..=crate::now_ms() as i64 + ttl).contains(&expires));
            let changes = || ops.with_response_db(|db| Ok(db.total_changes())).unwrap();
            let before = changes();
            save_scoped(&ops, &access, "same-response", &binding, scope).unwrap();
            assert_eq!(changes(), before);
            binding.provider.model = "new-native-default".into();
            save_scoped(&ops, &access, "same-response", &binding, scope).unwrap();
            assert_eq!(
                lookup_scoped(&ops, &access, "same-response", scope)
                    .unwrap()
                    .unwrap()
                    .provider
                    .model,
                "new-native-default"
            );
            for changed in [
                Binding {
                    model: "other-model".into(),
                    ..binding.clone()
                },
                Binding {
                    provider: Provider {
                        auth: "other-identity".into(),
                        ..binding.provider.clone()
                    },
                    ..binding.clone()
                },
            ] {
                assert_eq!(
                    save_scoped(&ops, &access, "same-response", &changed, scope)
                        .unwrap_err()
                        .code,
                    "RESPONSE_CHAIN_MISMATCH"
                );
            }
            ops.with_response_db(|db| {
                db.execute(
                    "UPDATE response_affinities SET expires=0 WHERE fingerprint=?1",
                    [format!("{scope}:same-response")],
                )
                .unwrap();
                Ok(())
            })
            .unwrap();
            binding.model = "replacement-model".into();
            save_scoped(&ops, &access, "same-response", &binding, scope).unwrap();
            assert_eq!(
                lookup_scoped(&ops, &access, "same-response", scope)
                    .unwrap()
                    .unwrap()
                    .model,
                binding.model
            );
            if scope == "search" {
                binding.native_tools = true;
                assert_eq!(
                    save_scoped(&ops, &access, "same-response", &binding, scope)
                        .unwrap_err()
                        .code,
                    "RESPONSE_CHAIN_MISMATCH"
                );
            }
        }
    }
}

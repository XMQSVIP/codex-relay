//! Read-only metadata selection. Never reserve a model slot or change conversation affinity.
use super::{
    AffinityKey, ClientAccess, Instant, Operations, SoftAffinity, Uuid, affinity_current, runtime,
};
use crate::{
    error::{Error, Result},
    operations::{DESKTOP_ACCOUNT, api_keys},
    provider::{Provider, valid_model_id},
};

impl Operations {
    pub(crate) fn prediction_route(
        &self,
        access: &ClientAccess,
        model: &str,
        hint: Option<SoftAffinity>,
    ) -> Result<(Uuid, Provider, String)> {
        if !valid_model_id(model) {
            return Err(Error::new("INVALID_INPUT", "模型 ID 格式无效。"));
        }
        let inner = self.inner.lock().unwrap();
        api_keys::validate_access(&inner, access)?;
        let target = inner
            .settings
            .model_mappings
            .iter()
            .find(|m| m.source == model)
            .map_or(model, |m| m.target.as_str());
        let mut allowed = false;
        for scope in access
            .scopes()
            .filter(|s| s.allows_here(model) && s.allows_here(target))
        {
            allowed = true;
            let preferred = hint
                .and_then(|h| {
                    inner
                        .runtime
                        .scheduling
                        .affinities
                        .get(&AffinityKey::new(scope, target, h))
                })
                .filter(|entry| {
                    !entry.ambiguous
                        && entry.expires > Instant::now()
                        && affinity_current(&inner, scope, entry)
                })
                .map(|entry| entry.account);
            let candidate = inner
                .settings
                .accounts
                .iter()
                .filter(|a| {
                    a.id != DESKTOP_ACCOUNT
                        && a.enabled
                        && !a.deleting
                        && a.belongs_to(scope.group_id)
                        && !inner.native_paused(a.id)
                        && !inner.proxy_changes.contains_key(&a.id)
                        && a.route.as_ref().is_some_and(|p| {
                            p.is_chatgpt_account()
                                && matches!(p.auth.split(':').nth(2), Some("managed" | "external"))
                        })
                        && runtime::available(&inner, a, Some(target))
                })
                .min_by_key(|a| Some(a.id) != preferred);
            if let Some(account) = candidate {
                return Ok((
                    account.id,
                    account.route.clone().unwrap(),
                    target.to_owned(),
                ));
            }
        }
        if !allowed {
            return Err(Error::new(
                "MODEL_NOT_ALLOWED",
                "此密钥未授权该模型或映射目标。",
            ));
        }
        Err(Error::new(
            "PREDICTION_UNAVAILABLE",
            "当前分组没有可用的独立 OAuth 预测配置。",
        ))
    }
}

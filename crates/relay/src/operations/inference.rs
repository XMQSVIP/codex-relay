use super::{ClientAccess, Lease, Operations, storage};
use crate::{
    error::{Error, Result},
    provider::Provider,
    streaming::StreamSummary,
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use uuid::Uuid;

impl Operations {
    pub(crate) fn has_api_key_routes(&self, group: Uuid) -> bool {
        // This is transport detection, not admission: paused/deleting routes
        // must still reach the normal route validation and rejection path.
        self.inner
            .lock()
            .unwrap()
            .settings
            .accounts
            .iter()
            .any(|a| {
                a.belongs_to(group)
                    && a.route
                        .as_ref()
                        .is_some_and(|p| p.execution == crate::provider::Execution::ApiKey)
            })
    }

    // Include disabled native routes: they can be enabled while a waiter is queued.
    pub(crate) fn has_native_routes(&self, group: Uuid) -> bool {
        self.inner
            .lock()
            .unwrap()
            .settings
            .accounts
            .iter()
            .any(|a| {
                a.belongs_to(group)
                    && a.route
                        .as_ref()
                        .is_some_and(|p| p.execution == crate::provider::Execution::Native)
            })
    }

    // Model discovery only needs authorized endpoints and their last catalog check.
    pub(crate) fn catalog_candidates(&self, access: &ClientAccess) -> Vec<(Uuid, String, u64)> {
        let inner = self.inner.lock().unwrap();
        inner
            .settings
            .accounts
            .iter()
            .filter(|a| a.enabled && access.scopes().any(|s| a.belongs_to(s.group_id)))
            .filter_map(|a| {
                let route = a
                    .route
                    .as_ref()
                    .filter(|p| p.execution == crate::provider::Execution::ApiKey)?;
                let checked = inner
                    .runtime
                    .catalogs
                    .get(&a.id)
                    .map_or(0, |c| c.checked_at);
                Some((a.id, route.base_url.clone(), checked))
            })
            .collect()
    }

    /// A stateless replay can leave a paused or runtime-blocked account.
    /// Use the scheduler's model-specific recovery and probe rules, without
    /// treating ordinary capacity pressure as a reason to break a binding.
    pub(crate) fn response_replay_provider(
        &self,
        id: Uuid,
        access: &ClientAccess,
        model: &str,
        unavailable_only: bool,
    ) -> Option<Provider> {
        let inner = self.inner.lock().unwrap();
        inner
            .settings
            .accounts
            .iter()
            .find(|a| {
                a.id == id
                    && !a.deleting
                    && access
                        .scopes()
                        .any(|s| s.allows_here(model) && a.belongs_to(s.group_id))
                    && (!unavailable_only
                        || !a.enabled
                        || !super::runtime::available(&inner, a, Some(model)))
            })
            .and_then(|a| a.route.clone())
    }

    pub fn configured_provider(&self, account: Uuid) -> Option<Provider> {
        self.inner
            .lock()
            .unwrap()
            .settings
            .accounts
            .iter()
            .find(|a| a.id == account)
            .and_then(|a| a.route.clone())
    }
    pub fn invalidate_credentials(&self, account: Uuid) -> Result<()> {
        Self::invalidate_credentials_except(&mut self.inner.lock().unwrap(), account, None, None)
    }
    pub(crate) fn invalidate_for_logout(
        &self,
        account: Uuid,
        lease: Option<&Lease>,
        revision: Option<u64>,
    ) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        if inner.pending.iter().any(|p| p.account == Some(account)) {
            return Err(Error::new("BUSY", "账户仍有排队中的操作，请完成后重试。"));
        }
        Self::invalidate_credentials_except(
            &mut inner,
            account,
            lease.map(Lease::request_id),
            revision,
        )
    }
    fn invalidate_credentials_except(
        inner: &mut super::Inner,
        account: Uuid,
        owner: Option<Uuid>,
        revision: Option<u64>,
    ) -> Result<()> {
        if inner
            .active
            .iter()
            .any(|(id, a)| a.account == Some(account) && Some(*id) != owner)
        {
            return Err(Error::new(
                "BUSY",
                "实例正在执行请求，请先停止或等待完成，再修改凭据。",
            ));
        }
        let mut next = inner.settings.clone();
        let policy = next
            .accounts
            .iter_mut()
            .find(|a| a.id == account)
            .ok_or_else(|| Error::new("NOT_FOUND", "账户不存在。"))?;
        if policy.deleting {
            return Err(Error::new("BUSY", "账户正在删除。"));
        }
        policy.route = None;
        let revision = revision.unwrap_or(next.revision);
        Self::save_with_cleanup(inner, next, revision, |db| {
            db.execute(
                "DELETE FROM account_quotas WHERE account_id=?1",
                [account.to_string()],
            )
            .map_err(storage)?;
            Ok(())
        })?;
        inner.runtime.quotas.remove(&account);
        Ok(())
    }
    /// Desktop debugging is not a client API account. Keep historical request
    /// records, but remove the reserved runtime entry from active configuration.
    pub fn remove_desktop_route(&self) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        let mut next = inner.settings.clone();
        let before = next.accounts.len();
        next.accounts
            .retain(|account| account.id != super::DESKTOP_ACCOUNT);
        if next.accounts.len() != before {
            let revision = next.revision;
            Self::save(&mut inner, next, revision)?;
        }
        Ok(())
    }
    pub fn sync_desktop_route(&self, provider: Option<Provider>) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        let mut next = inner.settings.clone();
        let id = super::DESKTOP_ACCOUNT;
        if let Some(account) = next.accounts.iter_mut().find(|a| a.id == id) {
            if account.route == provider {
                return Ok(());
            }
            account.route = provider;
        } else if let Some(provider) = provider {
            next.accounts.push(super::AccountPolicy {
                id,
                name: "桌面共享连接".into(),
                group_ids: vec![super::DEFAULT_GROUP],
                enabled: true,
                max_concurrency: 1,
                proxy: Default::default(),
                location: Default::default(),
                deleting: false,
                disabled_features: vec![],
                route: Some(provider),
            });
        } else {
            return Ok(());
        }
        let revision = next.revision;
        Self::save(&mut inner, next, revision)
    }
    pub fn set_inference_route(
        &self,
        account: Uuid,
        revision: u64,
        provider: Option<Provider>,
    ) -> Result<()> {
        if account == super::DESKTOP_ACCOUNT {
            return Err(Error::new(
                "INVALID_INPUT",
                "桌面连接仅用于本机调试；请在“客户端接入”配置本机配置实例或独立 OAuth 账户。",
            ));
        }
        let mut inner = self.inner.lock().unwrap();
        if provider.is_some()
            && (inner.active.values().any(|a| a.account == Some(account))
                || inner.pending.iter().any(|p| p.account == Some(account)))
        {
            return Err(Error::new(
                "BUSY",
                "账户仍有请求，请结束后再启用或更新路由。",
            ));
        }
        let mut next = inner.settings.clone();
        let policy = next
            .accounts
            .iter_mut()
            .find(|a| a.id == account)
            .ok_or_else(|| Error::new("NOT_FOUND", "账户不存在。"))?;
        if policy.deleting {
            return Err(Error::new("BUSY", "账户正在删除，不能修改路由。"));
        }
        policy.route = provider;
        Self::save(&mut inner, next, revision)
    }
    pub fn inference_route(&self, group: Uuid, model: &str) -> Result<(Uuid, Provider)> {
        self.select_inference_route(group, model, false)
    }
    pub fn native_inference_route(&self, group: Uuid, model: &str) -> Result<(Uuid, Provider)> {
        self.select_inference_route(group, model, true)
    }
    fn select_inference_route(
        &self,
        group: Uuid,
        model: &str,
        dedicated: bool,
    ) -> Result<(Uuid, Provider)> {
        let inner = self.inner.lock().unwrap();
        if inner.draining {
            return Err(Error::new("SERVICE_DRAINING", "服务正在退出。"));
        }
        if !inner
            .settings
            .groups
            .iter()
            .any(|g| g.id == group && g.enabled)
        {
            return Err(Error::new("API_KEY_GROUP_DISABLED", "授权分组不可用。"));
        }
        if !crate::provider::valid_model_id(model) {
            return Err(Error::new("INVALID_INPUT", "模型 ID 格式无效。"));
        }
        let candidates: Vec<_> = inner
            .settings
            .accounts
            .iter()
            .filter(|a| {
                a.belongs_to(group)
                    && a.enabled
                    && a.route.is_some()
                    && (!dedicated
                        || (a.id != super::DESKTOP_ACCOUNT
                            && a.route.as_ref().is_some_and(|p| {
                                p.execution == crate::provider::Execution::Native
                            })))
            })
            .collect();
        // Pin the selected account while queued; never replay a dispatched request.
        let selected = candidates.iter().min_by_key(|a| {
            (
                inner.proxy_changes.contains_key(&a.id),
                Self::active_count(&inner, Some(a.id), None)
                    + Self::queued_count(&inner, Some(a.id), None),
                a.id,
            )
        });
        selected
            .map(|a| (a.id, a.route.clone().unwrap()))
            .ok_or_else(|| {
                Error::new(
                    "INFERENCE_DISABLED",
                    "此分组没有可用的客户端模型路由，请在“客户端接入”启用同组的本机配置实例或独立 OAuth 账户。",
                )
            })
    }
    pub fn check_inference_route(
        &self,
        account: Uuid,
        access: &ClientAccess,
        provider: &Provider,
        model: &str,
    ) -> Result<()> {
        let inner = self.inner.lock().unwrap();
        super::api_keys::validate_access(&inner, access)?;
        Self::check_route(&inner, account, access, provider, model, None)
    }

    // Membership is fixed at admission, including for waiters promoted by the queue.
    // An active request never grants its former membership to another call.
    pub(crate) fn check_active_inference_route(
        &self,
        request: Uuid,
        account: Uuid,
        access: &ClientAccess,
        provider: &Provider,
        model: &str,
    ) -> Result<()> {
        let inner = self.inner.lock().unwrap();
        super::api_keys::validate_access(&inner, access)?;
        Self::check_route(&inner, account, access, provider, model, Some(request))
    }

    // A steer can be queued before selection. Check again when the worker sends it.
    pub(crate) fn check_steering_access(
        &self,
        access: &ClientAccess,
        account: Option<Uuid>,
    ) -> Result<()> {
        let inner = self.inner.lock().unwrap();
        super::api_keys::validate_access(&inner, access)?;
        if let Some(account) = account
            && !inner.settings.accounts.iter().any(|a| {
                a.id == account && a.enabled && access.scopes().any(|s| a.belongs_to(s.group_id))
            })
        {
            return Err(Error::new(
                "ROUTE_CHANGED",
                "当前分组已无权向此账户追加输入。",
            ));
        }
        Ok(())
    }

    pub(crate) fn check_test_media(&self, id: Uuid, features: &[super::Feature]) -> Result<()> {
        let inner = self.inner.lock().unwrap();
        if let Some(policy) = inner.settings.accounts.iter().find(|p| p.id == id)
            && let Some(feature) = features
                .iter()
                .find(|f| policy.disabled_features.contains(f))
        {
            return Err(Error::new(
                "CAPABILITY_UNAVAILABLE",
                &format!("账户已关闭{}。", feature.label()),
            ));
        }
        Ok(())
    }
    pub(crate) fn check_switch_target(&self, account: Uuid, model: &str) -> Result<()> {
        let inner = self.inner.lock().unwrap();
        if inner
            .runtime
            .isolation
            .get(&account)
            .is_some_and(|v| !v.available(&inner, account, Some(model)))
        {
            return Err(Error::new("ACCOUNT_ISOLATED", "目标模型或账户正在隔离。"));
        }
        Ok(())
    }
    pub(crate) fn check_steering_media(
        &self,
        access: &ClientAccess,
        account: Uuid,
        model: &str,
        features: &[super::Feature],
    ) -> Result<()> {
        let inner = self.inner.lock().unwrap();
        super::api_keys::validate_access(&inner, access)?;
        let policy = inner
            .settings
            .accounts
            .iter()
            .find(|a| {
                a.id == account
                    && a.enabled
                    && !a.deleting
                    && a.route.is_some()
                    && access
                        .scopes()
                        .any(|s| a.belongs_to(s.group_id) && s.allows_here(model))
            })
            .ok_or_else(|| Error::new("ROUTE_CHANGED", "当前账户或模型不允许追加输入。"))?;
        if let Some(feature) = features
            .iter()
            .find(|f| policy.disabled_features.contains(f))
        {
            return Err(Error::new(
                "CAPABILITY_UNAVAILABLE",
                &format!("账户已关闭{}。", feature.label()),
            ));
        }
        Ok(())
    }

    fn check_retained_inference_route(
        &self,
        account: Uuid,
        owner: Uuid,
        provider: &Provider,
        model: &str,
    ) -> Result<(Option<u64>, Vec<Uuid>)> {
        let inner = self.inner.lock().unwrap();
        let (access, expiry) = super::api_keys::current_access(&inner, owner)?;
        Self::check_route(&inner, account, &access, provider, model, None)?;
        Ok((expiry, access.scopes().map(|s| s.group_id).collect()))
    }

    // Subscribe before checking. Unrelated notifications cannot reset the timer.
    async fn authorization_lost(
        &self,
        owner: Uuid,
        account: Option<Uuid>,
        validate: impl Fn() -> Result<(Option<u64>, Vec<Uuid>)>,
    ) -> Error {
        use super::RouteChange;
        let mut changes = self.inner.lock().unwrap().route_changes.subscribe();
        loop {
            let (expiry, groups) = match validate() {
                Ok(snapshot) => snapshot,
                Err(error) => return error,
            };
            let delay = expiry.map_or(30_000, |at| at.saturating_sub(crate::now_ms()).min(30_000));
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_millis(delay)) => {},
                _ = async {
                    loop {
                        match changes.recv().await {
                            Ok(RouteChange::Key(id)) if id != owner => continue,
                            Ok(RouteChange::Account(id)) if Some(id) != account => continue,
                            Ok(RouteChange::Group(id)) if !groups.contains(&id) => continue,
                            // A lagged receiver also needs a fresh snapshot.
                            _ => break,
                        }
                    }
                } => {},
            }
        }
    }

    // Active requests keep their admitted scope. Only parked callbacks may
    // follow an authorized group move on their next admission.
    pub(crate) async fn active_route_lost(
        &self,
        job: &crate::inference::RequestJob,
        extra_model: Option<&str>,
    ) -> Error {
        self.authorization_lost(job.access.key_id, Some(job.account), || {
            let inner = self.inner.lock().unwrap();
            let key = super::api_keys::validate_access(&inner, &job.access)?;
            for model in
                std::iter::once(job.model.as_str()).chain(extra_model.filter(|m| *m != job.model))
            {
                Self::check_route(
                    &inner,
                    job.account,
                    &job.access,
                    &job.provider,
                    model,
                    Some(job.request_id),
                )?;
            }
            Ok((key.expires_at, key.group_ids))
        })
        .await
    }

    pub(crate) async fn admitted_key_lost(&self, access: &ClientAccess) -> Error {
        self.authorization_lost(access.key_id, None, || {
            let key = super::api_keys::validate_access(&self.inner.lock().unwrap(), access)?;
            Ok((key.expires_at, key.group_ids))
        })
        .await
    }

    pub(crate) async fn socket_key_lost(&self, owner: Uuid) -> Error {
        self.authorization_lost(owner, None, || {
            let (access, expiry) =
                super::api_keys::current_access(&self.inner.lock().unwrap(), owner)?;
            Ok((expiry, access.scopes().map(|s| s.group_id).collect()))
        })
        .await
    }

    pub(crate) async fn retained_route_lost(
        &self,
        account: Uuid,
        owner: Uuid,
        provider: &Provider,
        model: &str,
    ) {
        self.authorization_lost(owner, Some(account), || {
            self.check_retained_inference_route(account, owner, provider, model)
        })
        .await;
    }
    fn check_route(
        inner: &super::Inner,
        account: Uuid,
        access: &ClientAccess,
        provider: &Provider,
        model: &str,
        request: Option<Uuid>,
    ) -> Result<()> {
        if !inner.settings.accounts.iter().any(|a| {
            a.id == account
                && a.enabled
                && a.route.as_ref().is_some_and(|p| p.same_route(provider))
                && access.scopes().any(|s| {
                    s.allows_here(model)
                        && match request {
                            None => a.belongs_to(s.group_id),
                            Some(id) => inner.active.get(&id).is_some_and(|active| {
                                active.account == Some(account)
                                    && active.key_id == Some(access.key_id)
                                    && active.group == Some(s.group_id)
                            }),
                        }
                })
        }) {
            return Err(Error::new(
                "ROUTE_CHANGED",
                "模型授权或账户路由已变化，请检查账户接入配置。",
            ));
        }
        Ok(())
    }
    pub fn has_inference_routes(&self) -> bool {
        let inner = self.inner.lock().unwrap();
        inner.settings.accounts.iter().any(|a| {
            a.id != super::DESKTOP_ACCOUNT
                && a.enabled
                && a.route.is_some()
                && inner
                    .settings
                    .groups
                    .iter()
                    .any(|g| a.belongs_to(g.id) && g.enabled)
        })
    }
    // Resolve once at ingress, before binding lookup and admission. The chosen
    // target stays fixed while queued and goes through normal route checks.
    pub(crate) fn mapped_model(
        &self,
        access: &ClientAccess,
        source: &str,
    ) -> Result<Option<String>> {
        let inner = self.inner.lock().unwrap();
        let Some(rule) = inner
            .settings
            .model_mappings
            .iter()
            .find(|rule| rule.source == source)
        else {
            return Ok(None);
        };
        if !access
            .scopes()
            .any(|s| s.allows_here(source) && s.allows_here(&rule.target))
        {
            return Err(Error::new(
                "MODEL_NOT_ALLOWED",
                "此密钥未授权该模型或其映射目标。",
            ));
        }
        Ok(Some(rule.target.clone()))
    }

    pub(crate) fn apply_model_mapping(
        &self,
        access: &ClientAccess,
        body: &mut Value,
    ) -> Result<Option<String>> {
        if let Some(source) = body["model"].as_str()
            && let Some(target) = self.mapped_model(access, source)?
        {
            let original = source.to_owned();
            body["model"] = Value::String(target);
            return Ok(Some(original));
        }
        Ok(None)
    }

    pub fn inference_models(&self, access: Option<&ClientAccess>) -> Vec<String> {
        let inner = self.inner.lock().unwrap();
        Self::model_ids(&inner, access)
    }
    pub(crate) fn client_models(&self, access: &ClientAccess) -> Result<Vec<Value>> {
        let inner = self.inner.lock().unwrap();
        super::api_keys::validate_access(&inner, access)?;
        let mut known = std::collections::HashMap::<&str, Value>::new();
        for policy in inner.settings.accounts.iter().filter(|a| {
            a.enabled
                && !a.deleting
                && a.id != super::DESKTOP_ACCOUNT
                && access.scopes().any(|s| a.belongs_to(s.group_id))
        }) {
            let Some(route) = &policy.route else {
                continue;
            };
            let Some(catalog) = inner
                .runtime
                .catalogs
                .get(&policy.id)
                .filter(|c| !c.is_stale() && c.provider == super::runtime::fingerprint(route))
            else {
                continue;
            };
            for entry in &catalog.models {
                let Some(id) = entry["id"].as_str().filter(|id| {
                    access
                        .scopes()
                        .any(|s| policy.belongs_to(s.group_id) && s.allows_here(id))
                }) else {
                    continue;
                };
                let model = known.entry(id).or_insert_with(|| json!({}));
                for (from, to) in [
                    ("inputModalities", "input_modalities"),
                    ("supportedReasoningEfforts", "supported_reasoning_efforts"),
                    ("serviceTiers", "service_tiers"),
                ] {
                    if let Some(items) = entry[from].as_array() {
                        if model[to].is_null() {
                            model[to] = json!([]);
                        }
                        let list = model[to].as_array_mut().unwrap();
                        for item in items {
                            if from == "inputModalities"
                                && (item == "audio"
                                    && policy
                                        .disabled_features
                                        .contains(&super::Feature::AudioInput)
                                    || item == "image"
                                        && policy
                                            .disabled_features
                                            .contains(&super::Feature::ImageInput))
                            {
                                continue;
                            }
                            if !list.contains(item) {
                                list.push(item.clone());
                            }
                        }
                    }
                }
                for (from, to) in [
                    ("defaultReasoningEffort", "default_reasoning_effort"),
                    ("defaultServiceTier", "default_service_tier"),
                ] {
                    if entry[from].is_string() && model[to].is_null() {
                        model[to] = entry[from].clone();
                    }
                }
            }
        }
        Ok(Self::model_ids(&inner, Some(access))
            .into_iter()
            .map(|id| {
                let target = inner
                    .settings
                    .model_mappings
                    .iter()
                    .find(|m| m.source == id)
                    .map_or(id.as_str(), |m| m.target.as_str());
                let mut detail = known.get(target).cloned().unwrap_or_else(|| json!({}));
                detail["id"] = json!(id);
                detail["object"] = json!("model");
                detail["created"] = json!(0);
                detail["owned_by"] = json!("native-provider");
                detail
            })
            .collect())
    }
    fn model_ids(inner: &super::Inner, access: Option<&ClientAccess>) -> Vec<String> {
        let mut models = match access {
            Some(access) => access
                .scopes()
                .flat_map(|scope| Self::group_model_ids(inner, Some(scope)))
                .collect(),
            None => Self::group_model_ids(inner, None),
        };
        models.sort();
        models.dedup();
        models
    }
    fn group_model_ids(inner: &super::Inner, access: Option<&ClientAccess>) -> Vec<String> {
        let mut has_route = false;
        let mut models: Vec<_> = inner
            .settings
            .accounts
            .iter()
            .filter(|a| {
                a.id != super::DESKTOP_ACCOUNT
                    && !a.deleting
                    && a.enabled
                    && inner
                        .settings
                        .groups
                        .iter()
                        .any(|g| a.belongs_to(g.id) && g.enabled)
            })
            .filter(|a| access.is_none_or(|k| a.belongs_to(k.group_id)))
            .flat_map(|a| {
                a.route
                    .as_ref()
                    .map(|p| {
                        has_route = true;
                        let mut available = inner
                            .runtime
                            .catalogs
                            .get(&a.id)
                            .filter(|c| c.provider == super::runtime::fingerprint(p))
                            .map(|c| {
                                c.models
                                    .iter()
                                    .filter_map(|m| m["id"].as_str().map(str::to_owned))
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default();
                        if !p.model.is_empty() {
                            available.push(p.model.clone());
                        }
                        available
                    })
                    .unwrap_or_default()
            })
            .collect();
        if has_route {
            if let Some(key) = access {
                if !key.models.is_empty() {
                    models.clone_from(&key.models);
                } else if !key.group_models.is_empty() {
                    models.clone_from(&key.group_models);
                }
                models.retain(|id| key.allows_here(id));
            }
            for rule in &inner.settings.model_mappings {
                if access.is_none_or(|key| {
                    key.allows_here(&rule.source) && key.allows_here(&rule.target)
                }) {
                    models.push(rule.source.clone());
                } else {
                    models.retain(|id| id != &rule.source);
                }
            }
        }
        models
    }
}
impl Lease {
    /// Keep the exclusive maintenance reservation while invalidating the old route.
    pub(crate) fn invalidate_credentials(&self) -> Result<()> {
        let account = self
            .account_id
            .ok_or_else(|| Error::new("INVALID_INPUT", "缺少凭据账户。"))?;
        let mut inner = self.owner.inner.lock().unwrap();
        if !inner.active.get(&self.id).is_some_and(|a| {
            a.slot
                .is_some_and(|slot| slot.exclusive() && slot.counts_toward_limit())
        }) {
            return Err(Error::new("BUSY", "凭据修改需要独占账户。"));
        }
        Operations::invalidate_credentials_except(&mut inner, account, Some(self.id), None)
    }
    pub fn request_id(&self) -> Uuid {
        self.id
    }
    pub fn bind_client(&self, key: Uuid) -> Result<()> {
        let mut inner = self.owner.inner.lock().unwrap();
        if let Err(error) = inner.db.execute(
            "UPDATE requests SET key_id=?1,key_name=(SELECT name FROM api_keys WHERE id=?1) WHERE id=?2",
            params![key.to_string(), self.id.to_string()],
        ) {
            inner.storage_healthy = false;
            return Err(storage(error));
        }
        Ok(())
    }
    pub fn finish_inference(self, result: &Result<StreamSummary>) -> Result<()> {
        self.finish_inference_ref(result.as_ref())
    }

    pub(crate) fn finish_inference_ref(
        mut self,
        result: std::result::Result<&StreamSummary, &Error>,
    ) -> Result<()> {
        {
            let mut inner = self.owner.inner.lock().unwrap();
            let summary = result.ok();
            super::scheduler::finished(
                &mut inner,
                self.id,
                summary.is_some_and(|s| s.outcome == "completed"),
                result
                    .err()
                    .map(|e| e.code.as_str())
                    .or_else(|| summary.and_then(|s| s.error_code.as_deref())),
                summary.and_then(|s| s.first_delta_at),
            );
        }
        if let Ok(summary) = result {
            let mut inner = self.owner.inner.lock().unwrap();
            let saved = inner.db.execute("UPDATE requests SET input_tokens=?1,output_tokens=?2,native_thread_id=?3,native_turn_id=?4,cached_input_tokens=?6,first_response_ms=CASE WHEN ?7 IS NULL THEN NULL ELSE MAX(0,?7-started_at) END,first_delta_ms=?10,response_model=?8,response_service_tier=?9,reasoning_output_tokens=?11 WHERE id=?5",
                params![summary.usage.as_ref().map(|u|u.input_tokens as i64),summary.usage.as_ref().map(|u|u.output_tokens as i64),summary.thread_id,summary.turn_id,self.id.to_string(),summary.usage.as_ref().and_then(|u|u.cached_input_tokens).map(|n|n as i64),summary.first_delta_at.map(|at|at as i64),summary.response_model,summary.response_service_tier,summary.model_first_response_ms(),summary.usage.as_ref().and_then(|u|u.reasoning_output_tokens).map(|n|n as i64)]);
            if let Err(error) = saved {
                inner.storage_healthy = false;
                return Err(storage(error));
            }
        }
        let (status, code) = match result {
            Ok(s) if s.outcome == "completed" => ("succeeded", None),
            Ok(s) if s.outcome == "cancelled" => ("cancelled", s.error_code.as_deref()),
            Ok(s) => ("failed", s.error_code.as_deref()),
            Err(e) if ["STREAM_CANCELLED", "STREAM_CONSUMER_CLOSED"].contains(&e.code.as_str()) => {
                ("cancelled", Some(e.code.as_str()))
            }
            Err(e) => ("failed", Some(e.code.as_str())),
        };
        self.settle(status, code)
    }
}

pub(super) fn usage(db: &Connection, filter: &str, bind: &[&dyn rusqlite::ToSql]) -> Result<Value> {
    db.query_row(&format!("SELECT SUM(input_tokens),SUM(output_tokens),COUNT(input_tokens),SUM(cached_input_tokens),SUM(CASE WHEN cached_input_tokens IS NOT NULL THEN input_tokens END),COUNT(cached_input_tokens),SUM(reasoning_output_tokens),COUNT(reasoning_output_tokens) FROM retained_requests WHERE {filter}"),bind,|row| {
        let cached = row.get::<_,Option<i64>>(3)?;
        let known_input = row.get::<_,Option<i64>>(4)?;
        let rate = cached.zip(known_input).filter(|(_,input)|*input>0).map(|(cache,input)|cache as f64/input as f64);
        Ok(json!({"inputTokens":row.get::<_,Option<i64>>(0)?,"outputTokens":row.get::<_,Option<i64>>(1)?,"usageKnownRequests":row.get::<_,i64>(2)?,"cachedInputTokens":cached,"cacheKnownInputTokens":known_input,"cacheKnownRequests":row.get::<_,i64>(5)?,"cacheHitRate":rate,"reasoningOutputTokens":row.get::<_,Option<i64>>(6)?,"reasoningKnownRequests":row.get::<_,i64>(7)?}))
    }).map_err(storage)
}

#[cfg(test)]
mod retained_route_tests {
    use super::*;
    use crate::operations::{AccountInput, ApiKeyGroup, DEFAULT_GROUP, GroupInput};

    #[test]
    fn client_model_hints_respect_scope_age_and_disabled_media() {
        use crate::operations::{Feature, NativeCapabilities};
        let root = tempfile::tempdir().unwrap();
        let ops = Operations::open(root.path()).unwrap();
        let revision = || ops.snapshot()["revision"].as_u64().unwrap();
        let account = Uuid::new_v4();
        ops.register_accounts(&[(account, "test".into())]).unwrap();
        let route:Provider=serde_json::from_value(json!({"id":"private-provider","model":"m","baseUrl":"http://127.0.0.1:9/v1","auth":"none","requiredHeaders":[],"forwardHeaders":[],"mcpServers":[]})).unwrap();
        ops.set_inference_route(account, revision(), Some(route.clone()))
            .unwrap();
        let key = ops
            .create_api_key(
                serde_json::from_value(
                    json!({"name":"model hints","groupIds":[DEFAULT_GROUP],"models":["m"]}),
                )
                .unwrap(),
            )
            .unwrap();
        let access = ops.authenticate_api_key(&key.secret).unwrap();
        let mut catalog = NativeCapabilities {
            checked_at: crate::now_ms(),
            provider: crate::operations::runtime::fingerprint(&route),
            models: vec![
                json!({"id":"m","inputModalities":["text","image","audio"],"defaultReasoningEffort":"medium","serviceTiers":[{"id":"priority"}]}),
                json!({"id":"not-permitted","inputModalities":["audio"]}),
            ],
            ..Default::default()
        };
        ops.publish_capabilities(account, catalog.clone()).unwrap();
        let data = ops.client_models(&access).unwrap();
        assert_eq!(data.len(), 1);
        assert_eq!(
            data[0]["input_modalities"],
            json!(["text", "image", "audio"])
        );
        assert_eq!(data[0]["default_reasoning_effort"], "medium");
        assert!(!data[0].to_string().contains("private-provider"));
        ops.set_disabled_features(account, revision(), vec![Feature::AudioInput])
            .unwrap();
        assert!(
            ops.check_steering_media(&access, account, "m", &[Feature::AudioInput])
                .is_err()
        );
        assert_eq!(
            ops.client_models(&access).unwrap()[0]["input_modalities"],
            json!(["text", "image"])
        );
        catalog.stale = true;
        ops.publish_capabilities(account, catalog).unwrap();
        assert!(
            ops.client_models(&access).unwrap()[0]
                .get("input_modalities")
                .is_none()
        );
    }

    #[tokio::test]
    async fn only_the_admitted_request_keeps_membership_until_settlement() {
        let root = tempfile::tempdir().unwrap();
        let ops = Operations::open(root.path()).unwrap();
        let revision = || ops.snapshot()["revision"].as_u64().unwrap();
        let account = Uuid::new_v4();
        ops.register_accounts(&[(account, "shared".into())])
            .unwrap();
        let provider: Provider = serde_json::from_value(json!({
            "id":"fixture","model":"m","baseUrl":"http://127.0.0.1:9/v1",
            "auth":"none","requiredHeaders":[],"forwardHeaders":[],"mcpServers":[]
        }))
        .unwrap();
        ops.set_inference_route(account, revision(), Some(provider.clone()))
            .unwrap();
        let group = ops
            .save_group(
                None,
                serde_json::from_value(json!({
                    "revision":revision(),"name":"target","enabled":true
                }))
                .unwrap(),
            )
            .unwrap();
        ops.update_group_members(group, revision(), &[account], &[])
            .unwrap();
        let key = |name, group| {
            let created = ops
                .create_api_key(
                    serde_json::from_value(json!({
                        "name":name,"groupIds":[group],"models":["m"]
                    }))
                    .unwrap(),
                )
                .unwrap();
            ops.authenticate_api_key(&created.secret).unwrap()
        };
        let access = key("original", DEFAULT_GROUP);
        let sibling = key("other", DEFAULT_GROUP);
        let target = key("target", group);
        ops.set_global(revision(), 1).unwrap();
        let first = ops.acquire_client(account, &access).await.unwrap();
        let next = ops.acquire_client(account, &access);
        tokio::pin!(next);
        assert!(futures_util::poll!(&mut next).is_pending());
        first.complete(Ok(())).unwrap();
        let lease = next.await.unwrap();
        let id = lease.request_id();
        let job = crate::inference::RequestJob {
            request_id: id,
            account,
            access: access.clone(),
            provider: provider.clone(),
            model: "m".into(),
        };
        let running = ops.active_route_lost(&job, None);
        tokio::pin!(running);
        assert!(futures_util::poll!(&mut running).is_pending());
        ops.update_group_members(DEFAULT_GROUP, revision(), &[], &[account])
            .unwrap();
        job.revalidate(&ops).unwrap();
        assert!(futures_util::poll!(&mut running).is_pending());
        assert!(
            ops.check_inference_route(account, &access, &provider, "m")
                .is_err()
        );
        assert!(
            ops.check_retained_inference_route(account, access.key_id, &provider, "m")
                .is_err()
        );
        assert!(ops.check_steering_access(&access, Some(account)).is_err());
        assert!(
            ops.check_active_inference_route(id, account, &sibling, &provider, "m")
                .is_err()
        );
        assert!(
            ops.check_active_inference_route(id, account, &target, &provider, "m")
                .is_err()
        );
        assert!(job.check_route(&ops, &provider, "forbidden").is_err());
        let mut changed = provider.clone();
        changed.base_url.push_str("/changed");
        assert!(job.check_route(&ops, &changed, "m").is_err());
        assert_eq!(
            ops.acquire_client(account, &access)
                .await
                .err()
                .unwrap()
                .code,
            "ROUTE_CHANGED"
        );
        job.revalidate(&ops).unwrap();
        lease.complete(Ok(())).unwrap();
        assert_eq!(job.revalidate(&ops).unwrap_err().code, "ROUTE_CHANGED");
        let fresh = ops.acquire_client(account, &target).await.unwrap();
        ops.check_active_inference_route(fresh.request_id(), account, &target, &provider, "m")
            .unwrap();
        let active_job = crate::inference::RequestJob {
            request_id: fresh.request_id(),
            account,
            access: target.clone(),
            provider: provider.clone(),
            model: "m".into(),
        };
        let active = ops.active_route_lost(&active_job, None);
        let admitted = ops.admitted_key_lost(&target);
        let socket = ops.socket_key_lost(target.key_id);
        tokio::pin!(active, admitted, socket);
        assert!(futures_util::poll!(&mut active).is_pending());
        assert!(futures_util::poll!(&mut admitted).is_pending());
        assert!(futures_util::poll!(&mut socket).is_pending());
        ops.delete_api_key(target.key_id, 1).unwrap();
        assert!(futures_util::poll!(&mut active).is_ready());
        assert!(futures_util::poll!(&mut admitted).is_ready());
        assert!(futures_util::poll!(&mut socket).is_ready());
        assert_eq!(
            ops.check_active_inference_route(fresh.request_id(), account, &target, &provider, "m")
                .unwrap_err()
                .code,
            "INVALID_API_KEY"
        );
        drop(fresh);
        assert_eq!(ops.snapshot()["active"], 0);
    }

    #[tokio::test(start_paused = true)]
    async fn parked_turns_follow_current_permissions_without_relaxing_admitted_requests() {
        let root = tempfile::tempdir().unwrap();
        let ops = Operations::open(root.path()).unwrap();
        let revision = || ops.snapshot()["revision"].as_u64().unwrap();
        let target = ops
            .save_group(
                None,
                GroupInput {
                    models: None,
                    denied_models: None,
                    revision: revision(),
                    name: "target".into(),
                    enabled: true,
                },
            )
            .unwrap();
        let account = Uuid::new_v4();
        ops.register_accounts(&[(account, "synthetic".into())])
            .unwrap();
        let groups = |groups: Vec<Uuid>| {
            ops.set_account_groups(
                account,
                AccountInput {
                    revision: revision(),
                    group_id: DEFAULT_GROUP,
                    enabled: true,
                    max_concurrency: 2,
                },
                groups,
            )
            .unwrap()
        };
        groups(vec![DEFAULT_GROUP, target]);
        let provider: Provider = serde_json::from_value(json!({"id":"synthetic","model":"m","baseUrl":"http://127.0.0.1:1/v1","auth":"none","requiredHeaders":[],"forwardHeaders":[],"mcpServers":[]})).unwrap();
        ops.set_inference_route(account, revision(), Some(provider.clone()))
            .unwrap();
        let key = ops
            .create_api_key(
                serde_json::from_value(
                    json!({"name":"owner","groupIds":[DEFAULT_GROUP],"models":["m"]}),
                )
                .unwrap(),
            )
            .unwrap();
        let old = ops.authenticate_api_key(&key.secret).unwrap();
        assert_eq!(
            ops.check_retained_inference_route(account, old.key_id, &provider, "m")
                .unwrap()
                .0,
            None
        );
        let monitor = ops.retained_route_lost(account, old.key_id, &provider, "m");
        tokio::pin!(monitor);
        assert!(futures_util::poll!(&mut monitor).is_pending());
        ops.set_api_key_group(
            old.key_id,
            ApiKeyGroup {
                revision: 1,
                group_id: target,
            },
        )
        .unwrap();
        assert!(futures_util::poll!(&mut monitor).is_pending());
        assert!(
            ops.check_retained_inference_route(account, old.key_id, &provider, "m")
                .is_ok()
        );
        let mut changed_default = provider.clone();
        changed_default.model = "other-native-default".into();
        assert!(
            ops.check_retained_inference_route(account, old.key_id, &changed_default, "m")
                .is_ok()
        );
        assert_eq!(
            ops.check_inference_route(account, &old, &provider, "m")
                .unwrap_err()
                .code,
            "INVALID_API_KEY"
        );
        assert!(
            ops.check_retained_inference_route(account, old.key_id, &provider, "forbidden")
                .is_err()
        );
        let mut changed = provider.clone();
        changed.base_url.push_str("/changed");
        assert!(
            ops.check_retained_inference_route(account, old.key_id, &changed, "m")
                .is_err()
        );
        groups(vec![DEFAULT_GROUP]);
        assert!(futures_util::poll!(&mut monitor).is_ready());
        assert!(
            ops.check_retained_inference_route(account, old.key_id, &provider, "m")
                .is_err()
        );
        groups(vec![DEFAULT_GROUP, target]);
        for enabled in [false, true] {
            ops.save_group(
                Some(target),
                GroupInput {
                    models: None,
                    denied_models: None,
                    revision: revision(),
                    name: "target".into(),
                    enabled,
                },
            )
            .unwrap();
            assert_eq!(
                ops.check_retained_inference_route(account, old.key_id, &provider, "m")
                    .is_ok(),
                enabled
            );
        }
        for (sql, undo) in [
            (
                "UPDATE api_keys SET state='paused'",
                "UPDATE api_keys SET state='active'",
            ),
            (
                "UPDATE api_keys SET expires_at=1",
                "UPDATE api_keys SET expires_at=9223372036854775807",
            ),
            (
                "UPDATE api_keys SET models='[\"other\"]'",
                "UPDATE api_keys SET models='[\"m\"]'",
            ),
        ] {
            ops.inner.lock().unwrap().db.execute(sql, []).unwrap();
            assert!(
                ops.check_retained_inference_route(account, old.key_id, &provider, "m")
                    .is_err()
            );
            ops.inner.lock().unwrap().db.execute(undo, []).unwrap();
        }
        let deleted = ops.retained_route_lost(account, old.key_id, &provider, "m");
        tokio::pin!(deleted);
        assert!(futures_util::poll!(&mut deleted).is_pending());
        ops.delete_api_key(old.key_id, 2).unwrap();
        assert!(futures_util::poll!(&mut deleted).is_ready());
        assert!(
            ops.check_retained_inference_route(account, old.key_id, &provider, "m")
                .is_err()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn unrelated_key_changes_do_not_refresh_or_postpone_the_periodic_route_check() {
        use std::time::Duration;
        let root = tempfile::tempdir().unwrap();
        let ops = Operations::open(root.path()).unwrap();
        let account = Uuid::new_v4();
        ops.register_accounts(&[(account, "synthetic".into())])
            .unwrap();
        let provider: Provider = serde_json::from_value(json!({"id":"synthetic","model":"m","baseUrl":"http://127.0.0.1:1/v1","auth":"none","requiredHeaders":[],"forwardHeaders":[],"mcpServers":[]})).unwrap();
        ops.set_inference_route(
            account,
            ops.snapshot()["revision"].as_u64().unwrap(),
            Some(provider.clone()),
        )
        .unwrap();
        let key = ops
            .create_api_key(
                serde_json::from_value(json!({"name":"owner","groupIds":[DEFAULT_GROUP]})).unwrap(),
            )
            .unwrap();
        let owner = ops.authenticate_api_key(&key.secret).unwrap().key_id;
        let monitor = ops.retained_route_lost(account, owner, &provider, "m");
        let socket = ops.socket_key_lost(owner);
        tokio::pin!(monitor, socket);
        assert!(futures_util::poll!(&mut socket).is_pending());
        assert!(futures_util::poll!(&mut monitor).is_pending());
        // Simulate a change with no notification. Any early query would now revoke the turn.
        {
            let inner = ops.inner.lock().unwrap();
            inner
                .db
                .execute("UPDATE api_keys SET state='paused'", [])
                .unwrap();
            use crate::operations::RouteChange;
            for change in [
                RouteChange::Key(Uuid::new_v4()),
                RouteChange::Group(Uuid::new_v4()),
                RouteChange::Account(Uuid::new_v4()),
            ] {
                inner.route_changes.send(change).unwrap();
            }
        }
        tokio::time::advance(Duration::from_secs(29)).await;
        assert!(futures_util::poll!(&mut monitor).is_pending());
        assert!(futures_util::poll!(&mut socket).is_pending());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(futures_util::poll!(&mut monitor).is_ready());
        assert!(futures_util::poll!(&mut socket).is_ready());
        ops.inner
            .lock()
            .unwrap()
            .db
            .execute("UPDATE api_keys SET state='active'", [])
            .unwrap();
        let lagged = ops.socket_key_lost(owner);
        tokio::pin!(lagged);
        assert!(futures_util::poll!(&mut lagged).is_pending());
        ops.inner
            .lock()
            .unwrap()
            .db
            .execute("UPDATE api_keys SET state='paused'", [])
            .unwrap();
        // Losing notifications must trigger a fresh snapshot even before the safety timer.
        for _ in 0..40 {
            ops.inner
                .lock()
                .unwrap()
                .route_changes
                .send(crate::operations::RouteChange::Key(Uuid::new_v4()))
                .unwrap();
        }
        assert!(futures_util::poll!(&mut lagged).is_ready());
    }
}

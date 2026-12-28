//! Shared policy types, global settings and the revisioned commit boundary.
//! Child modules keep each mutation inside its original Inner lock.
mod accounts;
mod connection;
pub(crate) use connection::ConnectionInput;
mod groups;
mod snapshot;
#[cfg(test)]
mod tests;

use super::{Feature, Inner, Operations, api_keys, runtime, storage};
use crate::error::{Error, Result};
use crate::provider::valid_model_id;
use serde::{Deserialize, Serialize};
pub(crate) use snapshot::ConsoleView;
use uuid::Uuid;

fn default_trace_auto_update() -> bool {
    true
}
fn default_trace_skip_degraded() -> bool {
    false
}
fn default_queue_limit() -> u32 {
    64
}
fn default_queue_timeout() -> u32 {
    30
}
fn default_request_body_limit_mib() -> u32 {
    128
}
fn default_retention_days() -> u32 {
    30
}
fn default_native_affinity_ttl_hours() -> u32 {
    24
}
fn default_native_affinity_wait_seconds() -> u32 {
    5
}

pub const DEFAULT_ACCOUNT_CONCURRENCY: u32 = 5;
pub const DEFAULT_GROUP: Uuid = Uuid::nil();
pub const DESKTOP_ACCOUNT: Uuid = Uuid::from_u128(1);
pub(super) fn valid_name(name: &str) -> bool {
    !name.trim().is_empty() && name.chars().count() <= 60 && !name.chars().any(char::is_control)
}

fn account_groups<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<Uuid>, D::Error> {
    let groups = Vec::<Uuid>::deserialize(deserializer)?;
    if groups.is_empty() || groups.len() > 64 {
        return Err(serde::de::Error::custom("账户必须属于 1–64 个分组。"));
    }
    Ok(groups)
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Group {
    pub id: Uuid,
    pub name: String,
    pub enabled: bool,
    pub models: Vec<String>,
    pub denied_models: Vec<String>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccountPolicy {
    pub id: Uuid,
    pub name: String,
    #[serde(deserialize_with = "account_groups")]
    pub group_ids: Vec<Uuid>,
    pub enabled: bool,
    pub max_concurrency: u32,
    pub proxy: crate::app_server_proxy::ProxyConfig,
    pub location: crate::account_location::Config,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route: Option<crate::provider::Provider>,
    pub deleting: bool,
    pub disabled_features: Vec<Feature>,
}
impl AccountPolicy {
    pub(super) const MAX_CONCURRENCY: u32 = 30;

    pub(crate) fn valid_concurrency(limit: u32) -> bool {
        (1..=Self::MAX_CONCURRENCY).contains(&limit)
    }

    pub fn groups(&self) -> &[Uuid] {
        &self.group_ids
    }
    pub fn belongs_to(&self, group: Uuid) -> bool {
        self.groups().contains(&group)
    }
    pub(crate) fn allowed_features(&self) -> Vec<Feature> {
        std::iter::once(Feature::NamespacedTools)
            .chain(
                Feature::OPTIONAL
                    .into_iter()
                    .filter(|f| !self.disabled_features.contains(f)),
            )
            .collect()
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelMapping {
    pub source: String,
    pub target: String,
}

fn validate_mappings(rules: &[ModelMapping]) -> Result<()> {
    let mut sources = std::collections::HashSet::new();
    if rules.len() > 64 {
        return Err(Error::new("INVALID_INPUT", "最多可设置 64 条模型映射。"));
    }
    for rule in rules {
        if !valid_model_id(&rule.source) || !valid_model_id(&rule.target) {
            return Err(Error::new(
                "INVALID_INPUT",
                "模型 ID 只能包含英文字母、数字和 -_.:/，长度为 1–128 个字符。",
            ));
        }
        if rule.source == rule.target || !sources.insert(&rule.source) {
            return Err(Error::new(
                "INVALID_INPUT",
                "请求模型不能重复，且必须与目标模型不同。",
            ));
        }
    }
    Ok(())
}

fn model_mappings<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<ModelMapping>, D::Error> {
    let rules = Vec::deserialize(deserializer)?;
    validate_mappings(&rules).map_err(serde::de::Error::custom)?;
    Ok(rules)
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Settings {
    pub revision: u64,
    /// Remember the manual limit even while automatic capacity is selected.
    pub global_limit: u32,
    pub global_limit_auto: bool,
    pub queue_limit: u32,
    pub queue_timeout_seconds: u32,
    pub native_affinity_ttl_hours: u32,
    pub native_affinity_wait_seconds: u32,
    /// Zero selects memory-aware admission for Responses bodies.
    #[serde(rename = "requestBodyLimitMiB")]
    pub request_body_limit_mib: u32,
    pub retention_days: u32,
    #[serde(deserialize_with = "super::model_trace::Schedule::stored")]
    pub(crate) model_trace: super::model_trace::Schedule,
    pub(crate) model_trace_auto_update: bool,
    pub(crate) model_trace_skip_degraded: bool,
    // Set only while an already committed deletion is being reclaimed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) pending_history_cutoff: Option<i64>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "model_mappings"
    )]
    pub model_mappings: Vec<ModelMapping>,
    pub groups: Vec<Group>,
    // Presentation only. The order of accounts below is used for scheduling.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    account_order: Vec<Uuid>,
    pub accounts: Vec<AccountPolicy>,
}
// Compare only inputs to authorization. Display names, concurrency, queue,
// retention and request size settings cannot revoke an existing grant.
fn notify_route_changes(
    old: &Settings,
    next: &Settings,
    changes: &tokio::sync::broadcast::Sender<super::RouteChange>,
) {
    use super::RouteChange;
    let groups = next
        .groups
        .iter()
        .map(|g| (g.id, g))
        .collect::<std::collections::HashMap<_, _>>();
    for g in &old.groups {
        if groups.get(&g.id).is_none_or(|n| {
            g.enabled != n.enabled || g.models != n.models || g.denied_models != n.denied_models
        }) {
            let _ = changes.send(RouteChange::Group(g.id));
        }
    }
    let accounts = next
        .accounts
        .iter()
        .map(|a| (a.id, a))
        .collect::<std::collections::HashMap<_, _>>();
    for a in &old.accounts {
        if accounts.get(&a.id).is_none_or(|n| {
            a.enabled != n.enabled
                || a.group_ids != n.group_ids
                || match (&a.route, &n.route) {
                    (Some(p), Some(q)) => !p.same_route(q),
                    (None, None) => false,
                    _ => true,
                }
        }) {
            let _ = changes.send(RouteChange::Account(a.id));
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            revision: 1,
            global_limit: DEFAULT_ACCOUNT_CONCURRENCY,
            global_limit_auto: true,
            queue_limit: default_queue_limit(),
            queue_timeout_seconds: default_queue_timeout(),
            native_affinity_ttl_hours: default_native_affinity_ttl_hours(),
            native_affinity_wait_seconds: default_native_affinity_wait_seconds(),
            request_body_limit_mib: default_request_body_limit_mib(),
            retention_days: default_retention_days(),
            model_trace: Default::default(),
            model_trace_auto_update: default_trace_auto_update(),
            model_trace_skip_degraded: default_trace_skip_degraded(),
            pending_history_cutoff: None,
            model_mappings: vec![],
            groups: vec![Group {
                id: DEFAULT_GROUP,
                name: "默认分组".into(),
                models: vec![],
                denied_models: vec![],
                enabled: true,
            }],
            account_order: vec![],
            accounts: vec![],
        }
    }
}
impl Settings {
    pub(super) fn account_capacity(&self) -> u32 {
        self.accounts
            .iter()
            .filter(|account| !account.deleting)
            .fold(0u32, |total, account| {
                total.saturating_add(account.max_concurrency)
            })
    }

    pub(super) fn effective_global_limit(&self) -> u32 {
        if self.global_limit_auto {
            self.account_capacity()
        } else {
            self.global_limit
        }
    }
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GroupInput {
    pub models: Option<Vec<String>>,
    pub denied_models: Option<Vec<String>>,
    pub revision: u64,
    pub name: String,
    pub enabled: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccountInput {
    pub revision: u64,
    pub group_id: Uuid,
    pub enabled: bool,
    pub max_concurrency: u32,
}

impl Operations {
    pub(super) fn save(inner: &mut Inner, next: Settings, revision: u64) -> Result<()> {
        Self::save_with_cleanup(inner, next, revision, |_| Ok(()))
    }
    pub(super) fn save_with_cleanup(
        inner: &mut Inner,
        next: Settings,
        revision: u64,
        cleanup: impl FnOnce(&rusqlite::Connection) -> Result<()>,
    ) -> Result<()> {
        Self::commit_settings(inner, next, true, revision, cleanup)
    }
    fn commit_settings(
        inner: &mut Inner,
        mut next: Settings,
        wake_waiters: bool,
        revision: u64,
        cleanup: impl FnOnce(&rusqlite::Connection) -> Result<()>,
    ) -> Result<()> {
        if revision != inner.settings.revision {
            return Err(Error::new(
                "CONFIG_CONFLICT",
                "配置已被其他操作更新，请刷新后重试。",
            ));
        }
        next.revision = revision + 1;
        let removed_traces = inner.runtime.model_trace.removed(&inner.settings, &next);
        let removed_subscriptions = super::subscription::removed_routes(inner, &next);
        let tx = inner.db.transaction().map_err(storage)?;
        if next.retention_days != inner.settings.retention_days {
            super::retention::stage_retention(&tx, &mut next)?;
        }
        tx.execute(
            "UPDATE settings SET document=?1 WHERE id=1",
            [serde_json::to_string(&next)?],
        )
        .map_err(storage)?;
        for id in &removed_traces {
            tx.execute(
                "DELETE FROM account_model_trace WHERE account_id=?1",
                [id.to_string()],
            )
            .map_err(storage)?;
        }
        for id in &removed_subscriptions {
            tx.execute(
                "DELETE FROM account_subscriptions WHERE account_id=?1",
                [id.to_string()],
            )
            .map_err(storage)?;
        }
        cleanup(&tx)?;
        tx.commit().map_err(storage)?;
        // Publish runtime changes only after every durable change commits.
        for (id, caps) in &mut inner.runtime.catalogs {
            if !next.accounts.iter().any(|a| {
                a.id == *id
                    && a.route
                        .as_ref()
                        .is_some_and(|p| runtime::fingerprint(p) == caps.provider)
            }) {
                caps.stale = true;
                caps.verified_features.clear();
                caps.verified_model = None;
            }
        }
        // Explicit disable/delete wins over an already scheduled restart.
        let disabled: Vec<_> = next
            .accounts
            .iter()
            .filter(|a| {
                a.deleting
                    || (!a.enabled
                        && inner
                            .settings
                            .accounts
                            .iter()
                            .any(|old| old.id == a.id && old.enabled))
            })
            .map(|a| a.id)
            .collect();
        for id in disabled {
            if let Some(change) = inner.proxy_changes.get_mut(&id) {
                change.restart_allowed = false;
            }
        }
        inner
            .proxy_changes
            .retain(|id, _| next.accounts.iter().any(|a| a.id == *id && !a.deleting));
        super::rate_limit::invalidate(inner, &next);
        super::isolation::invalidate(inner, &next);
        inner
            .runtime
            .model_trace
            .invalidate(&inner.settings, &next, removed_traces);
        inner.runtime.scheduling.invalidate(&inner.settings, &next);
        for id in removed_subscriptions {
            inner.runtime.subscriptions.remove(&id);
        }
        if inner.route_changes.receiver_count() != 0 {
            notify_route_changes(&inner.settings, &next, &inner.route_changes);
        }
        inner.settings = next;
        if wake_waiters {
            inner.changed.notify_waiters();
        }
        Ok(())
    }

    pub fn set_global(&self, revision: u64, limit: u32) -> Result<()> {
        self.set_connection(ConnectionInput {
            revision,
            global_limit_auto: Some(false),
            global_limit: Some(limit),
            ..Default::default()
        })
    }
    pub fn set_global_auto(&self, revision: u64) -> Result<()> {
        self.set_connection(ConnectionInput {
            revision,
            global_limit_auto: Some(true),
            ..Default::default()
        })
    }

    pub fn set_queue(&self, revision: u64, limit: u32, timeout_seconds: u32) -> Result<()> {
        self.set_connection(ConnectionInput {
            revision,
            queue_limit: Some(limit),
            queue_timeout_seconds: Some(timeout_seconds),
            ..Default::default()
        })
    }
    pub fn set_model_mappings(&self, revision: u64, rules: Vec<ModelMapping>) -> Result<()> {
        self.set_connection(ConnectionInput {
            revision,
            model_mappings: Some(rules),
            ..Default::default()
        })
    }
    pub(crate) fn request_body_limit_mib(&self) -> u32 {
        self.inner.lock().unwrap().settings.request_body_limit_mib
    }

    pub fn set_request_body_limit(&self, revision: u64, mib: u32) -> Result<()> {
        self.set_connection(ConnectionInput {
            revision,
            request_body_limit_mib: Some(mib),
            ..Default::default()
        })
    }

    pub fn set_native_affinity(&self, revision: u64, hours: u32, wait_seconds: u32) -> Result<()> {
        self.set_connection(ConnectionInput {
            revision,
            native_affinity_ttl_hours: Some(hours),
            native_affinity_wait_seconds: Some(wait_seconds),
            ..Default::default()
        })
    }
}

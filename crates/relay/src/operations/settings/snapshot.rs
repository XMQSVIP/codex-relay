//! Read-only projections of settings and runtime state for the management API.
use super::{Inner, Operations, runtime};
use crate::operations::{model_trace, quota};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ConsoleView {
    Accounts,
    Groups,
    Keys,
    Guide,
    History,
    Queue,
    Connection,
    Security,
    Diagnostics,
}

impl Operations {
    // Project under the same consistency lock as the full snapshot. Avoid
    // computing per-account health, capabilities and quota for unrelated menus.
    pub(crate) fn console_snapshot(&self, view: ConsoleView, selected: Option<Uuid>) -> Value {
        if view == ConsoleView::Accounts {
            return self.account_snapshot(selected);
        }
        let inner = self.inner.lock().unwrap();
        let mut snapshot = Self::status_snapshot(&inner);
        match view {
            ConsoleView::Connection => {
                snapshot["modelTrace"] = model_trace::settings_view(&inner);
                Self::add_capacity(&inner, &mut snapshot);
                snapshot["modelMappings"] = json!(inner.settings.model_mappings);
            }
            ConsoleView::Groups => {
                snapshot["groups"] = Self::group_snapshot(&inner);
                snapshot["accounts"] = Value::Array(
                    inner
                        .settings
                        .accounts
                        .iter()
                        .map(|a| {
                            json!({
                                "id":a.id,"name":a.name,"groupIds":a.group_ids,"enabled":a.enabled,
                                "configured":a.route.is_some(),"maxConcurrency":a.max_concurrency,
                                "deleting":a.deleting,"queued":Self::queued_count(&inner,Some(a.id),None),
                                "active":Self::active_count(&inner,Some(a.id),None)
                            })
                        })
                        .collect(),
                );
            }
            ConsoleView::Keys => {
                snapshot["modelMappings"] = json!(inner.settings.model_mappings);
                snapshot["groups"] = json!(inner.settings.groups);
                snapshot["accounts"] = Value::Array(
                    inner
                        .settings
                        .accounts
                        .iter()
                        .map(|a| {
                            json!({
                                "groupIds":a.group_ids,"enabled":a.enabled,"deleting":a.deleting,
                                "model":a.route.as_ref().map(|route| &route.model),
                                "audioModels":a.route.as_ref().and_then(|route|inner.runtime.catalogs.get(&a.id).filter(|c|!c.is_stale() && c.provider==runtime::fingerprint(route) && !a.disabled_features.contains(&crate::operations::Feature::AudioInput)))
                                    .map(|c|c.models.iter().filter(|m|m["inputModalities"].as_array().is_some_and(|m|m.iter().any(|v|v=="audio"))).filter_map(|m|m["id"].as_str()).collect::<Vec<_>>()).unwrap_or_default()
                            })
                        })
                        .collect(),
                );
            }
            ConsoleView::History | ConsoleView::Queue => {
                snapshot["groups"] = Value::Array(
                    inner
                        .settings
                        .groups
                        .iter()
                        .map(|g| json!({"id":g.id,"name":g.name}))
                        .collect(),
                );
                if view == ConsoleView::History {
                    Self::add_capacity(&inner, &mut snapshot);
                    snapshot["accounts"] = Value::Array(
                        inner
                            .settings
                            .accounts
                            .iter()
                            .map(|a| {
                                json!({
                                    "id":a.id,"name":a.name,"groupIds":a.group_ids
                                })
                            })
                            .collect(),
                    );
                }
            }
            ConsoleView::Guide | ConsoleView::Diagnostics | ConsoleView::Security => {}
            ConsoleView::Accounts => unreachable!(),
        }
        snapshot
    }

    fn status_snapshot(inner: &Inner) -> Value {
        let has_enabled_degraded_account =
            inner.settings.accounts.iter().any(|a| {
                a.enabled && a.route.is_some() && inner.runtime.model_trace.has_warning(a.id)
            });
        json!({"revision":inner.settings.revision,"queued":inner.pending.len(),
            "hasEnabledDegradedAccount":has_enabled_degraded_account,
            "storageHealthy":inner.storage_healthy,"draining":inner.draining})
    }

    fn add_capacity(inner: &Inner, snapshot: &mut Value) {
        let settings = &inner.settings;
        snapshot["globalLimit"] = settings.effective_global_limit().into();
        snapshot["globalLimitAuto"] = settings.global_limit_auto.into();
        snapshot["manualGlobalLimit"] = settings.global_limit.into();
        snapshot["accountCapacity"] = settings.account_capacity().into();
        snapshot["queueLimit"] = settings.queue_limit.into();
        snapshot["queueTimeoutSeconds"] = settings.queue_timeout_seconds.into();
        snapshot["nativeAffinityTtlHours"] = settings.native_affinity_ttl_hours.into();
        snapshot["nativeAffinityWaitSeconds"] = settings.native_affinity_wait_seconds.into();
        snapshot["active"] = Self::active_count(inner, None, None).into();
        snapshot["requestBodyLimitMiB"] = settings.request_body_limit_mib.into();
        snapshot["retentionDays"] = settings.retention_days.into();
    }

    fn group_snapshot(inner: &Inner) -> Value {
        Value::Array(
            inner
                .settings
                .groups
                .iter()
                .map(|g| {
                    let mut value = serde_json::to_value(g).unwrap();
                    value["active"] = Self::active_count(inner, None, Some(g.id)).into();
                    value["queued"] = Self::queued_count(inner, None, Some(g.id)).into();
                    value["memberCount"] = inner
                        .settings
                        .accounts
                        .iter()
                        .filter(|a| a.belongs_to(g.id))
                        .count()
                        .into();
                    value
                })
                .collect(),
        )
    }

    pub fn snapshot(&self) -> Value {
        self.account_snapshot(None)
    }

    fn account_snapshot(&self, selected: Option<Uuid>) -> Value {
        let inner = self.inner.lock().unwrap();
        let mut batch = quota::UsageBatch::default();
        let mut snapshot = Self::status_snapshot(&inner);
        Self::add_capacity(&inner, &mut snapshot);
        snapshot["modelMappings"] = json!(inner.settings.model_mappings);
        snapshot["modelTrace"] = model_trace::settings_view(&inner);
        snapshot["groups"] = Self::group_snapshot(&inner);
        snapshot["accountOrder"] = json!(inner.settings.account_order);
        snapshot["accounts"] = Value::Array(
            inner
                .settings
                .accounts
                .iter()
                .filter(|a| selected.is_none_or(|id| id == a.id))
                .map(|a| {
                    let mut value = serde_json::to_value(a).unwrap();
                    value["features"] = json!(a.allowed_features());
                    value["locationStatus"] = self.locations.view(a.id, &a.location);
                    value["proxyStatus"] = inner
                        .proxy_changes
                        .get(&a.id)
                        .map(|c| c.view())
                        .unwrap_or_else(|| json!({"state":"applied"}));
                    value["active"] = Self::active_count(&inner, Some(a.id), None).into();
                    value["queued"] = Self::queued_count(&inner, Some(a.id), None).into();
                    value["modelTrace"] = inner.runtime.model_trace.view(a.id);
                    value["health"] = runtime::health_view(&inner, a);
                    value["quota"] = quota::view(&inner, a, &mut batch);
                    value["capabilities"] = runtime::catalog_view(&inner, a.id);
                    value
                })
                .collect(),
        );
        drop(inner);
        batch.fill(
            self,
            snapshot["accounts"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .map(|a| &mut a["quota"]),
        );
        snapshot
    }
}

//! Route selection and atomic admission into active or queued work.

use super::{
    AccountPolicy, Active, ClientAccess, DESKTOP_ACCOUNT, Entry, Feature, Group, Inner, Lease,
    Operations, Pending, Selection, Waiter, api_keys, runtime,
};
use crate::error::{Error, Result};
use rusqlite::params;
use std::{
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use uuid::Uuid;

#[cfg(test)]
mod tests;

// Logical bytes retained by requests waiting for capacity, independent of
// the number of slots. The pending entry owns its charge on all exit paths.
const QUEUE_BYTE_LIMIT: usize = 256 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CompactionTrigger {
    Auto,
    Manual,
    Unknown,
}

#[derive(Clone, Default)]
pub struct RoutingRequest {
    pub id: Uuid,
    pub model: String,
    /// Client-supplied ID only when a mapping changed it. Routing uses `model`.
    pub original_model: Option<String>,
    pub streaming: bool,
    /// A separate compaction request need not be manually triggered.
    pub compaction: Option<CompactionTrigger>,
    pub endpoint: Option<String>,
    pub client_transport: Option<String>,
    pub original_reasoning_effort: Option<String>,
    pub reasoning_effort: Option<String>,
    pub service_tier: Option<String>,
    pub user_agent: Option<String>,
    pub subagent_kind: Option<String>,
    pub features: Vec<Feature>,
    pub class: super::RequestClass,
    pub soft_affinity: Option<super::SoftAffinity>,
    pub parent_affinity: Option<[u8; 32]>,
}

// The scheduling JSON captures model routing even while a queued request
// has no account decision. Write both together when the waiter is admitted.
pub(super) fn routing_snapshot(
    original_model: Option<&str>,
    original_reasoning_effort: Option<&str>,
    compaction: Option<CompactionTrigger>,
    decision: Option<&super::scheduler::Decision>,
) -> Option<String> {
    #[derive(serde::Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Snapshot<'a> {
        #[serde(skip_serializing_if = "Option::is_none")]
        original_model: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        original_reasoning_effort: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        compaction_trigger: Option<CompactionTrigger>,
        #[serde(flatten)]
        decision: Option<&'a super::scheduler::Decision>,
    }

    let compaction_trigger = compaction.filter(|t| *t != CompactionTrigger::Unknown);
    (original_model.is_some()
        || original_reasoning_effort.is_some()
        || compaction_trigger.is_some()
        || decision.is_some())
    .then(|| {
        serde_json::to_string(&Snapshot {
            original_reasoning_effort,
            original_model,
            compaction_trigger,
            decision,
        })
        .expect("finite scheduling scores")
    })
}

#[derive(Clone, Copy)]
pub(super) struct Cooldown {
    pub until: tokio::time::Instant,
    isolated: bool,
}

impl Selection {
    pub(super) fn waiting_for_home(&self, until: tokio::time::Instant) -> bool {
        self.busy_home && tokio::time::Instant::now() < until
    }

    pub(super) fn cooldown_error(&self, deadline: tokio::time::Instant) -> Option<Error> {
        if self.rejection.as_ref()?.code != "CONCURRENCY_LIMIT" {
            return None;
        }
        let blocked = self.cooldown.filter(|b| b.until >= deadline)?;
        let remaining = blocked
            .until
            .saturating_duration_since(tokio::time::Instant::now());
        let seconds = (remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0)).max(1);
        let (code, reason) = if blocked.isolated {
            ("ACCOUNT_ISOLATED", "候选账户或请求模型暂不可用")
        } else {
            ("ACCOUNT_COOLDOWN", "候选账户均在限流冷却中")
        };
        let mut error = Error::new(code, &format!("{reason}，请在 {seconds} 秒后重试。"));
        error.retry_after = codex_http_client::RetryAfter::from_delay(remaining);
        Some(error)
    }
}

// Include busy candidates: a single non-cooling route might free up in time.
fn first_recovery<'a>(
    inner: &Inner,
    candidates: impl Iterator<Item = &'a AccountPolicy>,
    model: Option<&str>,
) -> Option<Cooldown> {
    let mut result: Option<Cooldown> = None;
    for account in candidates {
        let rate = super::rate_limit::current(inner, account).and_then(|s| s.until());
        let fault = inner
            .runtime
            .isolation
            .get(&account.id)
            .and_then(|s| s.until(model));
        let until = rate.max(fault)?;
        result = Some(Cooldown {
            until: result.map_or(until, |r| r.until.min(until)),
            isolated: fault > rate || result.is_some_and(|r| r.isolated),
        });
    }
    result
}

// Diagnostics participate in maintenance exclusion without using client capacity.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Slot {
    Shared,
    Exclusive,
    Maintenance,
    Diagnostic,
    PausedDiagnostic,
}

impl Slot {
    pub(super) fn counts_toward_limit(self) -> bool {
        !matches!(self, Self::Diagnostic | Self::PausedDiagnostic)
    }

    pub(super) fn exclusive(self) -> bool {
        !matches!(self, Self::Shared | Self::Diagnostic)
    }
}

impl Operations {
    pub(super) fn active_count(inner: &Inner, account: Option<Uuid>, group: Option<Uuid>) -> usize {
        inner
            .active
            .values()
            .filter(|a| {
                a.slot.is_some_and(Slot::counts_toward_limit)
                    && account.is_none_or(|id| a.account == Some(id))
                    && group.is_none_or(|id| a.group == Some(id))
            })
            .count()
    }
    pub(super) fn global_full(inner: &Inner) -> bool {
        // Keep one administrative slot before any accounts exist.
        Self::active_count(inner, None, None)
            >= inner.settings.effective_global_limit().max(1) as usize
    }
    fn denial(
        inner: &Inner,
        account: Option<&AccountPolicy>,
        group: Option<&Group>,
        slot: Slot,
        global_full: bool,
    ) -> Option<Error> {
        if account.is_some_and(|a| inner.proxy_changes.contains_key(&a.id)) {
            return Some(Error::new(
                "CONCURRENCY_LIMIT",
                "账户代理正在切换，等待恢复。",
            ));
        }
        if !matches!(slot, Slot::Maintenance | Slot::PausedDiagnostic)
            && (account.is_some_and(|a| !a.enabled) || group.is_some_and(|g| !g.enabled))
        {
            return Some(Error::new("ROUTE_DISABLED", "账户或分组已暂停。"));
        }
        if account.is_some_and(|a| inner.native_paused(a.id)) {
            return Some(Error::new(
                "CONCURRENCY_LIMIT",
                "原生版本正在切换，等待恢复。",
            ));
        }
        if slot.counts_toward_limit() && global_full {
            return Some(Error::new("CONCURRENCY_LIMIT", "已达到全局并发上限。"));
        }
        // 登录、凭据导入和实例维护改变整个账户；它们与客户端推理互斥，不能按普通并发叠加。
        if account.is_some_and(|a| {
            inner.active.values().any(|active| {
                active.account == Some(a.id)
                    && active
                        .slot
                        .is_some_and(|held| slot.exclusive() || held.exclusive())
            })
        }) {
            return Some(Error::new(
                "CONCURRENCY_LIMIT",
                "等待账户维护或现有请求完成。",
            ));
        }
        if slot.counts_toward_limit()
            && account.is_some_and(|a| {
                Self::active_count(inner, Some(a.id), None) >= a.max_concurrency as usize
            })
        {
            return Some(Error::new("CONCURRENCY_LIMIT", "已达到账户并发上限。"));
        }
        None
    }
    pub(super) fn diagnostic_available(inner: &Inner, a: &AccountPolicy) -> bool {
        Self::denial(inner, Some(a), None, Slot::Diagnostic, false).is_none()
    }
    fn has_unwarned_alternative(
        inner: &Inner,
        account: Uuid,
        group: Uuid,
        routing: Option<&RoutingRequest>,
    ) -> bool {
        inner.settings.accounts.iter().any(|candidate| {
            candidate.id != account
                && candidate.id != DESKTOP_ACCOUNT
                && candidate.belongs_to(group)
                && candidate.enabled
                && !candidate.deleting
                && !inner.runtime.model_trace.has_warning(candidate.id)
                && routing.is_none_or(|request| {
                    candidate.route.is_some() && runtime::requirements(inner, candidate, request)
                })
        })
    }
    pub(super) fn select(
        inner: &Inner,
        account_id: Option<Uuid>,
        group_id: Option<Uuid>,
        limited: bool,
        client: Option<&ClientAccess>,
        routing: Option<&RoutingRequest>,
        slot: Slot,
    ) -> Result<Selection> {
        let Some(access) = client else {
            if routing.is_some() {
                return Err(Error::new("MODEL_NOT_ALLOWED", "此密钥未授权该模型。"));
            }
            return Self::select_group(inner, account_id, group_id, limited, None, routing, slot);
        };
        // Validate once and scan the entire priority list under the same reservation lock.
        let key = api_keys::validate_access(inner, access)?;
        if !access.scopes().any(|s| Some(s.group_id) == group_id) {
            return Err(Error::new("ROUTE_CHANGED", "请求不属于密钥授权分组。"));
        }
        let mut unavailable = None;
        let mut waiting: Option<Selection> = None;
        let mut permitted = false;
        for scope in access.scopes() {
            if routing.is_some_and(|r| {
                !scope.allows_here(&r.model)
                    || r.original_model
                        .as_deref()
                        .is_some_and(|m| !scope.allows_here(m))
            }) {
                continue;
            }
            permitted = true;
            // A continuation can never fail over to an unrelated account.
            if let Some(id) = account_id
                && inner
                    .settings
                    .accounts
                    .iter()
                    .any(|a| a.id == id && !a.belongs_to(scope.group_id))
            {
                continue;
            }
            let mut choice = Self::select_group(
                inner,
                account_id,
                Some(scope.group_id),
                limited,
                Some((scope, &key)),
                routing,
                slot,
            )?;
            // A bound continuation cannot move to the alternative. Apply this
            // policy on every selection, even while a key or account is full.
            if let Some(id) = account_id
                && inner.settings.model_trace_skip_degraded
                && inner.runtime.model_trace.has_warning(id)
                && choice
                    .rejection
                    .as_ref()
                    .is_none_or(|e| e.code == "CONCURRENCY_LIMIT")
                && Self::has_unwarned_alternative(inner, id, scope.group_id, routing)
            {
                choice.rejection = Some(Error::new(
                    "INFERENCE_DISABLED",
                    "续聊已绑定疑似降智账户，无法切换账户。请重新开始会话。",
                ));
                return Ok(choice);
            }
            if choice.rejection.is_none() || choice.key_full {
                return Ok(choice);
            }
            if choice
                .rejection
                .as_ref()
                .is_some_and(|e| e.code == "CONCURRENCY_LIMIT")
            {
                // A fallback group can recover before the selected group's slot frees up.
                let earliest = waiting
                    .as_ref()
                    .and_then(|w| w.recovery_at)
                    .into_iter()
                    .chain(choice.recovery_at)
                    .min();
                if waiting
                    .as_ref()
                    .is_none_or(|w| choice.cooldown.map(|c| c.until) < w.cooldown.map(|c| c.until))
                {
                    waiting = Some(choice);
                }
                if let Some(w) = &mut waiting {
                    w.recovery_at = earliest;
                }
            } else if unavailable.is_none() {
                unavailable = Some(choice);
            }
        }
        waiting.or(unavailable).ok_or_else(|| {
            if permitted {
                Error::new("ROUTE_CHANGED", "账户已不属于请求授权的分组。")
            } else {
                Error::new("MODEL_NOT_ALLOWED", "此密钥未授权该模型。")
            }
        })
    }
    fn select_group(
        inner: &Inner,
        account_id: Option<Uuid>,
        group_id: Option<Uuid>,
        limited: bool,
        policy: Option<(&ClientAccess, &api_keys::ApiKeyView)>,
        routing: Option<&RoutingRequest>,
        slot: Slot,
    ) -> Result<Selection> {
        let (client, key) = policy.unzip();
        let mut account = account_id
            .map(|id| {
                inner
                    .settings
                    .accounts
                    .iter()
                    .find(|a| a.id == id)
                    .cloned()
                    .ok_or_else(|| Error::new("NOT_FOUND", "账户不存在。"))
            })
            .transpose()?;
        if account.as_ref().is_some_and(|a| a.deleting) {
            return Err(Error::new("BUSY", "账户正在删除，不能启动新操作。"));
        }
        let group = if let Some(id) = group_id.or_else(|| {
            account.as_ref().map(|a| {
                inner
                    .settings
                    .groups
                    .iter()
                    .find(|g| a.belongs_to(g.id) && g.enabled)
                    .map_or(a.groups()[0], |g| g.id)
            })
        }) {
            Some(
                inner
                    .settings
                    .groups
                    .iter()
                    .find(|g| g.id == id)
                    .cloned()
                    .ok_or_else(|| Error::new("NOT_FOUND", "分组不存在。"))?,
            )
        } else {
            None
        };
        if let (Some(account), Some(group_id)) = (&account, group_id)
            && !account.belongs_to(group_id)
        {
            return Err(Error::new("ROUTE_CHANGED", "账户已不属于请求授权的分组。"));
        }
        let mut rejection = None;
        let mut cooldown = None;
        let mut recovery_at = None;
        let model = routing.map(|r| r.model.as_str());
        let mut capacity_blocked = false;
        let mut busy_home = false;
        let global_full = Self::global_full(inner);
        let mut scheduling = account
            .as_ref()
            .and(routing)
            .map(|_| super::scheduler::Decision::bound());
        if let (Some(account), Some(request)) = (&account, routing) {
            if request.class == super::RequestClass::HostedTools
                && !account
                    .route
                    .as_ref()
                    .is_some_and(|p| p.execution == crate::provider::Execution::ApiKey)
            {
                return Err(Error::new(
                    "CAPABILITY_UNAVAILABLE",
                    "当前响应链绑定的原生账户不支持托管工具或远程媒体，请在支持该能力的 API Key 直连账户开始新会话。",
                ));
            }
            let disabled = runtime::disabled_requirements(account, request);
            if !disabled.is_empty() {
                return Err(Error::new(
                    "CAPABILITY_UNAVAILABLE",
                    &format!(
                        "响应链绑定账户已手动关闭请求能力：{}。请在账户的高级能力中重新允许，或从请求中移除对应能力。",
                        disabled.join("、")
                    ),
                ));
            }
        }
        if account.is_none() && group_id.is_some() {
            let g = group.as_ref().unwrap();
            let mut candidates: Vec<_> = inner
                .settings
                .accounts
                .iter()
                .filter(|a| a.belongs_to(g.id) && a.enabled && !a.deleting)
                .filter(|a| {
                    routing.is_none_or(|r| {
                        a.id != DESKTOP_ACCOUNT
                            && a.route.is_some()
                            && runtime::requirements(inner, a, r)
                    })
                })
                .collect();
            // Affinity, dispatch and cooldown must consider the same routes.
            // Keep busy accounts here because they may free up before the deadline.
            let had_candidates = !candidates.is_empty();
            if client.is_some() && inner.settings.model_trace_skip_degraded {
                candidates.retain(|a| !inner.runtime.model_trace.has_warning(a.id));
            }
            let start = inner
                .cursor
                .get(&g.id)
                .and_then(|last| candidates.iter().position(|a| a.id == *last))
                .map_or(0, |i| i + 1);
            // Only static capacity denials survive the rest of a locked scan.
            // A cooldown or quota window may expire even while we hold the lock.
            capacity_blocked = !candidates.is_empty();
            let available: Vec<_> = (0..candidates.len())
                .map(|offset| candidates[(start + offset) % candidates.len()])
                .filter(|a| {
                    if Self::denial(inner, Some(a), Some(g), slot, global_full).is_some() {
                        return false;
                    }
                    capacity_blocked = false;
                    if routing.is_none() || runtime::available(inner, a, model) {
                        return true;
                    }
                    if let Some(at) = runtime::recovery_at(inner, a, model) {
                        recovery_at = Some(at.min(recovery_at.unwrap_or(at)));
                    }
                    false
                })
                .collect();
            if let (Some(request), Some(access)) = (routing, client) {
                if let Some((chosen, decision)) =
                    super::scheduler::choose(inner, &available, access, request)
                {
                    busy_home =
                        super::scheduler::busy_home(inner, &candidates, access, request, &chosen);
                    account = Some(chosen);
                    scheduling = Some(decision);
                }
            } else {
                account = available.first().map(|a| (*a).clone());
            }
            if account.is_none() {
                if client.is_some() && g.enabled {
                    cooldown = first_recovery(inner, candidates.iter().copied(), model);
                }
                rejection = if !g.enabled {
                    Some(Error::new("ROUTE_DISABLED", "账户或分组已暂停。"))
                } else if had_candidates && candidates.is_empty() {
                    Some(Error::new(
                        "INFERENCE_DISABLED",
                        "此分组的账户均检测为疑似降智，已按设置跳过。",
                    ))
                } else if candidates.is_empty()
                    && routing.is_some_and(|r| r.class == super::RequestClass::HostedTools)
                {
                    Some(Error::new(
                        "CAPABILITY_UNAVAILABLE",
                        "当前分组没有允许该托管工具或远程媒体请求的 API Key 直连账户。",
                    ))
                } else if candidates.is_empty() {
                    Some(
                        if let Some(request) = routing.filter(|_| {
                            inner.settings.accounts.iter().any(|a| {
                                a.belongs_to(g.id)
                                    && a.id != DESKTOP_ACCOUNT
                                    && a.enabled
                                    && !a.deleting
                                    && a.route.is_some()
                            })
                        }) {
                            let disabled = inner
                                .settings
                                .accounts
                                .iter()
                                .filter(|a| {
                                    a.belongs_to(g.id)
                                        && a.id != DESKTOP_ACCOUNT
                                        && a.enabled
                                        && !a.deleting
                                        && a.route.is_some()
                                })
                                .flat_map(|a| runtime::disabled_requirements(a, request))
                                .collect::<std::collections::BTreeSet<_>>()
                                .into_iter()
                                .collect::<Vec<_>>();
                            Error::new(
                                "CAPABILITY_UNAVAILABLE",
                                &format!(
                                    "分组内可用账户的手动策略阻止了请求能力：{}。请在账户的高级能力中重新允许，或从请求中移除对应能力；无需运行能力验证。",
                                    disabled.join("、")
                                ),
                            )
                        } else if routing.is_some() {
                            Error::new("INFERENCE_DISABLED", "此分组没有可用的客户端模型路由。")
                        } else {
                            Error::new("NO_ELIGIBLE_ACCOUNT", "分组没有启用的账户。")
                        },
                    )
                } else {
                    Self::denial(inner, None, Some(g), slot, global_full)
                        .or_else(|| Some(Error::new("CONCURRENCY_LIMIT", "组内账户并发已满。")))
                };
            }
        }
        if limited && rejection.is_none() {
            rejection = Self::denial(inner, account.as_ref(), group.as_ref(), slot, global_full);
            capacity_blocked = rejection.is_some();
        }
        if client.is_some()
            && rejection.is_none()
            && let Some(a) = &account
            && !runtime::available(inner, a, model)
        {
            recovery_at = runtime::recovery_at(inner, a, model);
            rejection = Some(Error::new("CONCURRENCY_LIMIT", "账户暂时受限，等待恢复。"));
        }
        let key_full = limited
            && rejection.is_none()
            && key.as_ref().is_some_and(|key| {
                key.max_concurrency > 0
                    && inner
                        .active
                        .values()
                        .filter(|active| active.key_id == Some(key.id))
                        .count()
                        >= key.max_concurrency as usize
            });
        if key_full {
            rejection = Some(Error::new(
                "CONCURRENCY_LIMIT",
                "已达到此 API Key 的并发上限。",
            ));
        }
        if account_id.is_some() && client.is_some() && rejection.is_some() {
            cooldown = first_recovery(inner, account.iter(), model);
        }
        Ok(Selection {
            cooldown,
            recovery_at,
            busy_home,
            key_expiry: key.and_then(|k| k.expires_at),
            capacity_blocked,
            key_full,
            account,
            group,
            rejection,
            scheduling,
        })
    }
    pub(super) fn first_eligible(inner: &Inner) -> Option<Uuid> {
        Self::next_waiter(inner).map(|p| p.id)
    }
    pub(super) fn next_waiter(inner: &Inner) -> Option<&Pending> {
        if inner.pending.is_empty() {
            return None;
        }
        let global_full = Self::global_full(inner);
        let now = tokio::time::Instant::now();
        // A full key cannot become eligible again within this lock acquisition.
        let mut full = std::collections::HashSet::new();
        // Skip only routes proven to have no slots in this scan. Include all
        // inputs to runtime::requirements and distinguish exclusive maintenance.
        // Key permissions and scheduling scores are never reused for admission.
        let mut blocked = std::collections::HashSet::new();
        for p in &inner.pending {
            // Chats waiting on maintenance can resume even at full capacity.
            if (global_full && p.slot.counts_toward_limit())
                || p.deadline <= now
                || p.client.as_ref().is_some_and(|c| full.contains(&c.key_id))
            {
                continue;
            }
            let route = (
                p.account,
                p.group,
                p.client.is_none(),
                p.slot,
                p.routing.as_ref().map(|r| (r.class, r.features.as_slice())),
            );
            // Two otherwise identical primary routes may have different fallback groups.
            let single = p.client.as_ref().is_none_or(|c| c.alternatives.is_empty());
            if single && blocked.contains(&route) {
                continue;
            }
            let Ok(selection) = Self::select(
                inner,
                p.account,
                p.group,
                true,
                p.client.as_ref(),
                p.routing.as_ref(),
                p.slot,
            ) else {
                continue;
            };
            if selection.rejection.is_none() && !selection.waiting_for_home(p.affinity_until) {
                return Some(p);
            }
            if single && selection.capacity_blocked {
                blocked.insert(route);
            }
            if selection.key_full {
                if let Some(client) = &p.client {
                    full.insert(client.key_id);
                }
            }
        }
        None
    }
    pub(super) fn queued_count(inner: &Inner, account: Option<Uuid>, group: Option<Uuid>) -> usize {
        inner
            .pending
            .iter()
            .filter(|p| {
                account.is_none_or(|id| p.account == Some(id))
                    && group.is_none_or(|id| p.group == Some(id))
            })
            .count()
    }
    // Non-waiting admission is reserved for maintenance and synchronous callers.
    pub fn begin(
        self: &Arc<Self>,
        account_id: Option<Uuid>,
        group_id: Option<Uuid>,
        kind: &str,
        action: &str,
        limited: bool,
    ) -> Result<Lease> {
        match self.enter(
            account_id,
            group_id,
            kind,
            action,
            (limited, false, false),
            None,
            None,
        )? {
            Entry::Ready(lease) => Ok(lease),
            Entry::Waiting(_) => unreachable!("waiting was disabled"),
        }
    }
    // Explicit maintenance of a paused account still reserves execution capacity,
    // so resuming it cannot admit a client request on top of that operation.
    pub(crate) fn begin_account_maintenance(
        self: &Arc<Self>,
        account: Uuid,
        kind: &str,
        action: &str,
    ) -> Result<Lease> {
        match self.enter(
            Some(account),
            None,
            kind,
            action,
            (true, false, true),
            None,
            None,
        )? {
            Entry::Ready(lease) => Ok(lease),
            Entry::Waiting(_) => unreachable!("maintenance never queues"),
        }
    }
    pub async fn acquire(
        self: &Arc<Self>,
        account_id: Option<Uuid>,
        group_id: Option<Uuid>,
        kind: &str,
        action: &str,
    ) -> Result<Lease> {
        match self.enter(
            account_id,
            group_id,
            kind,
            action,
            (true, true, false),
            None,
            None,
        )? {
            Entry::Ready(lease) => Ok(lease),
            Entry::Waiting(waiter) => waiter.wait().await,
        }
    }
    pub async fn acquire_client(
        self: &Arc<Self>,
        account: Uuid,
        access: &ClientAccess,
    ) -> Result<Lease> {
        match self.enter(
            Some(account),
            Some(access.group_id),
            "inference",
            "responses",
            (true, true, false),
            Some(access.clone()),
            None,
        )? {
            Entry::Ready(lease) => Ok(lease),
            Entry::Waiting(waiter) => waiter.wait().await,
        }
    }
    // Reads and deletes use the same key/account limits, queue and route checks,
    // but are not generations or samples for the scheduling algorithm.
    pub(crate) async fn acquire_response_access(
        self: &Arc<Self>,
        access: &ClientAccess,
        request: RoutingRequest,
        account: Uuid,
        delete: bool,
    ) -> Result<Lease> {
        match self.enter(
            Some(account),
            Some(access.group_id),
            "response_access",
            if delete {
                "responses.delete"
            } else {
                "responses.retrieve"
            },
            (true, true, false),
            Some(access.clone()),
            Some((request, 0)),
        )? {
            Entry::Ready(lease) => Ok(lease),
            Entry::Waiting(waiter) => waiter.wait().await,
        }
    }

    pub async fn acquire_inference(
        self: &Arc<Self>,
        access: &ClientAccess,
        request: RoutingRequest,
    ) -> Result<Lease> {
        self.acquire_inference_on(access, request, None).await
    }
    pub(crate) async fn acquire_inference_on(
        self: &Arc<Self>,
        access: &ClientAccess,
        request: RoutingRequest,
        account: Option<Uuid>,
    ) -> Result<Lease> {
        self.acquire_sized(access, request, account, 0).await
    }
    pub(crate) async fn acquire_sized(
        self: &Arc<Self>,
        access: &ClientAccess,
        request: RoutingRequest,
        account: Option<Uuid>,
        bytes: usize,
    ) -> Result<Lease> {
        if request
            .reasoning_effort
            .as_deref()
            .is_some_and(|effort| !crate::responses::valid_effort(effort))
        {
            return Err(Error::new("INVALID_INPUT", "推理强度无效。"));
        }
        if !crate::provider::valid_model_id(&request.model) {
            return Err(Error::new("INVALID_INPUT", "模型 ID 格式无效。"));
        }
        let action = match request.class {
            super::RequestClass::ImageGeneration => "images.generations",
            super::RequestClass::ImageEdit => "images.edits",
            super::RequestClass::Search => "web.search",
            super::RequestClass::Multimodal
                if request
                    .endpoint
                    .as_deref()
                    .is_some_and(crate::profiles::cloud::endpoint) =>
            {
                "codex.media"
            }
            _ if request.compaction.is_some() => "responses.compact",
            _ => "responses",
        };
        match self.enter(
            account,
            Some(access.group_id),
            "inference",
            action,
            (true, true, false),
            Some(access.clone()),
            Some((request, bytes)),
        )? {
            Entry::Ready(lease) => Ok(lease),
            Entry::Waiting(waiter) => waiter.wait().await,
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn enter(
        self: &Arc<Self>,
        account_id: Option<Uuid>,
        group_id: Option<Uuid>,
        kind: &str,
        action: &str,
        mode: (bool, bool, bool),
        client: Option<ClientAccess>,
        routing: Option<(RoutingRequest, usize)>,
    ) -> Result<Entry> {
        let (routing, bytes) = routing.map_or((None, 0), |(r, b)| (Some(r), b));
        let (limited, wait, maintenance) = mode;
        let key_id = client.as_ref().map(|access| access.key_id);
        let mut inner = self.inner.lock().unwrap();
        if (limited
            || matches!(
                action,
                "quota_reset" | "quota_reset_auto" | "subscription_refresh" | "export_credentials"
            ))
            && inner.draining
        {
            return Err(Error::new(
                "SERVICE_DRAINING",
                "服务正在退出，不再接收新的执行请求。",
            ));
        }
        if !inner.storage_healthy {
            return Err(Error::new(
                "OPERATIONS_STORAGE",
                "统计写入曾失败，请检查磁盘并重启服务。",
            ));
        }
        let trace = (kind == "diagnostic" && action == "model_trace")
            .then(|| super::model_trace::admission(&inner, account_id))
            .transpose()?;
        let slot = if trace.is_some() || (kind == "diagnostic" && action == "chat_test") {
            if maintenance {
                Slot::PausedDiagnostic
            } else {
                Slot::Diagnostic
            }
        } else if maintenance {
            Slot::Maintenance
        } else if client.is_some() {
            Slot::Shared
        } else {
            Slot::Exclusive
        };
        let mut selected = Self::select(
            &inner,
            account_id,
            trace.as_ref().map(|probe| probe.group).or(group_id),
            limited,
            client.as_ref(),
            routing.as_ref(),
            slot,
        )?;
        // Non-queued maintenance (including quota and subscription readers)
        // can also start an account process, even without a capacity reservation.
        if !limited
            && selected
                .account
                .as_ref()
                .is_some_and(|a| inner.native_paused(a.id))
        {
            return Err(Error::new("BUSY", "原生版本正在切换，请稍后重试。"));
        }
        if limited
            && slot.counts_toward_limit()
            && selected.rejection.is_none()
            && Self::first_eligible(&inner).is_some()
        {
            selected.rejection = Some(Error::new(
                "CONCURRENCY_LIMIT",
                "等待先进入队列的可执行请求。",
            ));
        }
        // A deferred background probe has not issued a request. Do not create
        // a rejected history row on each capacity notification.
        if trace.as_ref().is_some_and(|probe| probe.automatic)
            && let Some(error) = selected.rejection.take()
        {
            inner.runtime.model_trace.waiting_for_maintenance = true;
            return Err(error);
        }
        let now = tokio::time::Instant::now();
        let timeout = Duration::from_secs(u64::from(inner.settings.queue_timeout_seconds));
        let deadline = now + timeout;
        // One budget from admission, including time blocked by other limits.
        // Leave a dispatch opportunity even when the preference exceeds the timeout.
        let affinity_until = if account_id.is_none()
            && routing.as_ref().is_some_and(|r| r.soft_affinity.is_some())
            && crate::native_cache::enabled()
        {
            now + Duration::from_secs(u64::from(inner.settings.native_affinity_wait_seconds))
                .min(timeout.saturating_sub(Duration::from_millis(100)))
        } else {
            now
        };
        if wait && let Some(error) = selected.cooldown_error(deadline) {
            selected.rejection = Some(error);
        }
        let must_wait = wait
            && selected
                .rejection
                .as_ref()
                .is_some_and(|e| e.code == "CONCURRENCY_LIMIT");
        // A soft preference alone must not turn an available route into a 429.
        let prefer_wait =
            wait && selected.rejection.is_none() && selected.waiting_for_home(affinity_until);
        let queued = (must_wait || prefer_wait)
            && inner.pending.len() < inner.settings.queue_limit as usize
            && (bytes == 0
                || inner
                    .pending
                    .iter()
                    .fold(bytes, |total, p| total.saturating_add(p.bytes))
                    <= QUEUE_BYTE_LIMIT);
        if must_wait && !queued {
            selected.rejection = Some(Error::new("QUEUE_FULL", "等待队列已满，请稍后重试。"));
        }
        if queued {
            selected.rejection = None;
            selected.scheduling = None;
            // A group request chooses its account when capacity actually becomes available.
            if account_id.is_none() {
                selected.account = None;
            }
        }
        let rejection = selected.rejection;
        let scheduling = if rejection.is_none() && kind != "response_access" {
            selected.scheduling
        } else {
            None
        };
        let account = selected.account;
        let group = selected.group;
        let id = routing.as_ref().map_or_else(Uuid::new_v4, |r| r.id);
        let now = crate::now_ms() as i64;
        // Background quota refreshes and startup use non-waiting maintenance
        // admission. Reserve capacity without journaling routine retries.
        // Waiting callers still need a journal row for queue inspection.
        let journaled =
            wait || kind != "management" || !matches!(action, "quota_refresh" | "auto_start");
        if journaled {
            // Include routing metadata in the initial journal write. Readers
            // must never observe a partially initialized inference record.
            let request = routing.as_ref();
            let status = if queued {
                "queued"
            } else if rejection.is_some() {
                "rejected"
            } else {
                "running"
            };
            let probe = account
                .as_ref()
                .filter(|_| client.is_some() && status == "running" && kind == "inference")
                .map(|a| a.id);
            super::quota::journal(&mut inner, probe, id,
                "INSERT INTO requests(
                    id,started_at,finished_at,kind,action,account_id,account_name,group_id,group_name,
                    status,duration_ms,error_code,wait_ms,key_id,key_name,model,reasoning_effort,
                    user_agent,streaming,scheduling,subagent_kind,service_tier,endpoint,client_transport
                ) VALUES(
                    ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,
                    (SELECT name FROM api_keys WHERE id=?14),?15,?16,?17,?18,?19,?20,?21,?22,?23
                )",
                params![
                    id.to_string(),
                    now,
                    rejection.as_ref().map(|_|now),
                    kind,
                    action,
                    account.as_ref().map(|a|a.id.to_string()),
                    account.as_ref().map(|a|a.name.as_str()),
                    group.as_ref().map(|g|g.id.to_string()),
                    group.as_ref().map(|g|g.name.as_str()),
                    status,
                    rejection.as_ref().map(|_|0),
                    rejection.as_ref().map(|e|e.code.as_str()),
                    (!queued).then_some(0),
                    key_id.map(|id|id.to_string()),
                    request.map(|r|r.model.as_str()).or_else(||trace.as_ref().map(|probe|probe.model.as_str())),
                    request.map(|r|r.reasoning_effort.as_deref().unwrap_or("default"))
                        .or_else(||trace.as_ref().map(|probe|probe.reasoning_effort.as_deref().unwrap_or("default"))),
                    request.and_then(|r|r.user_agent.as_deref()),
                    request.map(|r|r.streaming),
                    routing_snapshot(request.and_then(|r| r.original_model.as_deref()), request.and_then(|r| r.original_reasoning_effort.as_deref()), request.and_then(|r| r.compaction), scheduling.as_ref()),
                    request.and_then(|r|r.subagent_kind.as_deref()),
                    request.and_then(|r|r.service_tier.as_deref()),
                    request.and_then(|r|r.endpoint.as_deref()),
                    request.and_then(|r|r.client_transport.as_deref()),
                ],
            )?;
        }
        if let Some(error) = rejection {
            return Err(error);
        }
        let group_id = group.as_ref().map(|g| g.id);
        if queued {
            let started = Instant::now();
            let cancellation = Arc::new(OnceLock::new());
            let wake = Arc::new(tokio::sync::Notify::new());
            inner.pending.push_back(Pending {
                display: Arc::new(super::QueueLabels {
                    started_at: now,
                    kind: kind.into(),
                    action: action.into(),
                    account: account.as_ref().map(|a| a.name.clone()),
                    group: group.as_ref().map(|g| g.name.clone()),
                }),
                bytes,
                wake: wake.clone(),
                routing,
                id,
                account: account_id,
                group: group_id,
                client,
                slot,
                deadline,
                affinity_until,
                started,
                cancellation: cancellation.clone(),
            });
            return Ok(Entry::Waiting(Waiter {
                check_at: deadline,
                wake,
                owner: self.clone(),
                id,
                started,
                deadline,
                finished: false,
                cancellation,
            }));
        }
        let provider = account.as_ref().and_then(|a| a.route.clone());
        let account_id = account.map(|a| a.id);
        if kind != "response_access"
            && let (Some(a), Some(g)) = (account_id, group_id)
        {
            inner.cursor.insert(g, a);
        }
        if client.is_some() {
            super::rate_limit::claim(&mut inner, account_id, id);
            super::isolation::claim(&mut inner, account_id, id);
        }
        if let (Some(access), Some(request), Some(account), Some(decision)) =
            (&client, &routing, account_id, &scheduling)
        {
            super::scheduler::admitted(
                &mut inner,
                id,
                access.scope(group_id.unwrap()),
                request,
                account,
                decision,
            );
        }
        inner.active.insert(
            id,
            Active {
                account: account_id,
                group: group_id,
                slot: limited.then_some(slot),
                key_id,
                stale_proxy: false,
            },
        );
        Ok(Entry::Ready(Lease {
            group_id,
            journaled,
            model: routing.map(|r| r.model),
            retry_after: None,
            provider,
            owner: self.clone(),
            id,
            started: Instant::now(),
            account_id,
            finished: false,
        }))
    }
}

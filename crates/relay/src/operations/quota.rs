//! Normalized quota evidence. No credentials or upstream response documents are stored.
use super::{AccountPolicy, Inner, Operations, runtime, storage};
use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use uuid::Uuid;
mod benefits;
pub(super) mod usage;
pub use benefits::{
    Credits, QuotaReading, ResetCredits, ResetRequest, normalize_reading, reset_context,
};
pub(super) use usage::UsageBatch;

const PROBE_INTERVAL_MS: u64 = 300_000;

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaWindow {
    pub bucket: String,
    pub window: String,
    pub used_percent: Option<f64>,
    pub duration_mins: Option<u64>,
    pub resets_at: Option<u64>,
    pub reached: bool,
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaSnapshot {
    #[serde(default)]
    pub credits: Option<Credits>,
    #[serde(default)]
    pub reset_credits: Option<ResetCredits>,
    pub status: String,
    pub checked_at: u64,
    #[serde(default)]
    pub attempted_at: u64,
    pub windows: Vec<QuotaWindow>,
    pub error_code: Option<String>,
    pub blocked: bool,
    // Workspace restrictions are independent of window percentages. Persist
    // this distinction across restarts, without exposing it as an API field.
    #[serde(default)]
    pub(super) workspace_blocked: bool,
    #[serde(default)]
    pub(super) refresh_requested: bool,
    pub retry_at: Option<u64>,
    pub candidate_at: Option<u64>,
    pub probe_at: u64,
    #[serde(default)]
    pub probe_request: Option<Uuid>,
    pub identity: String,
    pub generation: String,
    #[serde(default)]
    pub verified: bool,
}

impl QuotaSnapshot {
    fn record_failure(&mut self, code: &str, now: u64) {
        self.refresh_requested = false;
        self.status = match code {
            "QUOTA_UNSUPPORTED" => "unsupported",
            "QUOTA_TIMEOUT" | "RPC_TIMEOUT" | "RPC_CLOSED" | "RPC_REMOTE" | "RPC_QUEUE_FULL"
                if !matches!(self.status.as_str(), "retrying" | "error") =>
            {
                "retrying"
            }
            _ => "error",
        }
        .into();
        self.error_code = Some(code.into());
        self.attempted_at = now;
    }
}

pub fn identity(account: Uuid, credential: Option<&crate::oauth::Credential>) -> String {
    credential
        .and_then(|c| {
            c.identity
                .subject
                .as_ref()
                .map(|_| crate::oauth::fingerprint(&c.identity))
        })
        .unwrap_or_else(|| format!("account:{account}"))
}

pub fn normalize(raw: &Value) -> Result<Vec<QuotaWindow>> {
    normalize_windows(raw).map(|(windows, _)| windows)
}

fn normalize_windows(raw: &Value) -> Result<(Vec<QuotaWindow>, bool)> {
    let buckets: Vec<(&str, &Value)> = if let Some(map) = raw["rateLimitsByLimitId"].as_object() {
        map.iter().take(32).map(|(k, v)| (k.as_str(), v)).collect()
    } else if raw["rateLimits"].is_object() {
        vec![(
            raw["rateLimits"]["limitId"].as_str().unwrap_or("codex"),
            &raw["rateLimits"],
        )]
    } else {
        return Err(Error::new(
            "QUOTA_UNSUPPORTED",
            "原生版本未提供可识别的额度数据。",
        ));
    };
    let mut windows = vec![];
    let mut workspace_blocked = false;
    for (bucket, value) in buckets {
        if bucket.len() > 128 {
            continue;
        }
        // Only the documented general Codex bucket can constrain the whole account.
        // Other metered buckets have no reliable model mapping in this gateway.
        let reason = value["rateLimitReachedType"]
            .as_str()
            .or_else(|| value["rateLimitReachedType"]["type"].as_str());
        let credits =
            value["credits"]["hasCredits"] == true || value["credits"]["unlimited"] == true;
        let general =
            bucket == "codex" && (value["limitId"].is_null() || value["limitId"] == "codex");
        let workspace = general
            && (value["spendControlReached"] == true
                || matches!(
                    reason,
                    Some(
                        "workspace_owner_credits_depleted"
                            | "workspace_member_credits_depleted"
                            | "workspace_owner_usage_limit_reached"
                            | "workspace_member_usage_limit_reached"
                            | "credits_depleted"
                            | "workspace_limit_reached"
                            | "spend_control_limit_reached"
                    )
                ));
        workspace_blocked |= workspace;
        let reached = workspace
            || general
                && (reason == Some("usage_limit_reached")
                    || reason == Some("rate_limit_reached") && !credits);
        let mut found = false;
        for name in ["primary", "secondary"] {
            let v = &value[name];
            if !v.is_object() {
                continue;
            }
            found = true;
            windows.push(QuotaWindow {
                bucket: bucket.into(),
                window: name.into(),
                used_percent: v["usedPercent"]
                    .as_f64()
                    .filter(|n| n.is_finite() && *n >= 0.0),
                duration_mins: v["windowDurationMins"].as_u64(),
                resets_at: v["resetsAt"].as_u64().and_then(|s| s.checked_mul(1000)),
                reached,
            });
        }
        if reached && !found {
            windows.push(QuotaWindow {
                bucket: bucket.into(),
                reached,
                ..Default::default()
            });
        }
    }
    Ok((windows, workspace_blocked))
}

pub(super) fn current<'a>(inner: &'a Inner, account: &AccountPolicy) -> Option<&'a QuotaSnapshot> {
    inner.runtime.quotas.get(&account.id).filter(|q| {
        account
            .route
            .as_ref()
            .is_some_and(|p| q.generation == runtime::fingerprint(p))
    })
}

// A notification can arrive after a newer read. Only an explicit read can
// move a known reset backwards. Never fill a new period with old usage.
fn accept_notification(window: &mut QuotaWindow, previous: &[QuotaWindow]) -> bool {
    let Some(old) = previous
        .iter()
        .find(|old| old.bucket == window.bucket && old.window == window.window)
    else {
        return true;
    };
    if window.resets_at < old.resets_at {
        // An explicit restriction without a timestamp still applies.
        if window.resets_at.is_some() || !window.reached {
            return false;
        }
        window.resets_at = old.resets_at;
    }
    if window.used_percent.is_none() && !window.reached {
        return false;
    }
    if window.resets_at == old.resets_at {
        window.duration_mins = window.duration_mins.or(old.duration_mins);
    }
    true
}

fn exhausted_reset(windows: &[QuotaWindow], now: u64) -> Option<u64> {
    windows
        .iter()
        .filter(|w| w.bucket == "codex" && w.used_percent.is_some_and(|p| p >= 100.0))
        .filter_map(|w| w.resets_at.filter(|at| *at > now))
        .max()
}

// Called under the admission lock, before the failed lease releases its slot.
// A turn can fail before the first quota read, or without any quota notification.
pub(super) fn exhausted(inner: &mut Inner, id: Uuid, provider: &crate::provider::Provider) {
    let generation = runtime::fingerprint(provider);
    let snapshot = inner
        .runtime
        .quotas
        .get(&id)
        .filter(|q| q.generation == generation);
    let now = crate::now_ms();
    let block = |q: &mut QuotaSnapshot| {
        // Keep a known restriction. For a turn-only failure without a reset
        // time, bound recovery attempts to the existing single-probe interval.
        if !q.blocked || q.retry_at.is_some_and(|at| at <= now) {
            q.retry_at =
                exhausted_reset(&q.windows, now).or(Some(now.saturating_add(PROBE_INTERVAL_MS)));
        }
        q.blocked = true;
        q.candidate_at = None;
        q.probe_request = None;
    };
    let mut changes = if let Some(snapshot) = snapshot.filter(|q| q.verified) {
        identity_changes(inner, &snapshot.identity, block)
    } else {
        let mut snapshot = snapshot.cloned().unwrap_or_else(|| QuotaSnapshot {
            identity: format!("account:{id}"),
            generation,
            status: "unknown".into(),
            ..Default::default()
        });
        block(&mut snapshot);
        vec![(id, snapshot)]
    };
    // Concurrent failures sharing a quota need only one background read.
    let request = !changes.iter().any(|(_, q)| q.refresh_requested);
    if request && let Some((_, q)) = changes.iter_mut().find(|(account, _)| *account == id) {
        q.refresh_requested = true;
    }
    if persist(inner, changes).is_err() {
        inner.storage_healthy = false;
        inner.changed.notify_waiters();
    } else if request {
        inner.runtime.quota_refresh.notify_one();
    }
}

pub(super) fn probe_due(q: &QuotaSnapshot) -> Option<u64> {
    if !q.verified {
        return None;
    }
    Some(
        q.retry_at?
            .max(q.probe_at.saturating_add(PROBE_INTERVAL_MS)),
    )
}

pub(super) fn available(inner: &Inner, account: &AccountPolicy) -> bool {
    let Some(q) = current(inner, account).filter(|q| q.blocked) else {
        return true;
    };
    let now = crate::now_ms();
    probe_due(q).is_some_and(|t| t <= now)
        && !inner.active.values().any(|a| {
            a.account
                .and_then(|id| inner.runtime.quotas.get(&id))
                .is_some_and(|other| other.identity == q.identity)
        })
}
// Only probe admissions need a multi-statement transaction. The journal row
// and the shared probe reservation must become visible together.
pub(super) fn journal(
    inner: &mut Inner,
    account: Option<Uuid>,
    request: Uuid,
    sql: &'static str,
    params: impl rusqlite::Params,
) -> Result<()> {
    let identity = account
        .and_then(|id| inner.runtime.quotas.get(&id))
        .filter(|q| q.blocked)
        .map(|q| q.identity.clone());
    let write = |db: &rusqlite::Connection| {
        if db.prepare_cached(sql)?.execute(params)? != 1 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        Ok(())
    };
    let Some(identity) = identity else {
        return write(&inner.db).map_err(storage);
    };
    let now = crate::now_ms();
    let changes = identity_changes(inner, &identity, |q| {
        q.probe_at = now;
        q.probe_request = Some(request);
    });
    let result = persist_with(inner, changes, write);
    if result.is_err() {
        inner.storage_healthy = false;
        inner.changed.notify_waiters();
    }
    result
}

fn identity_changes(
    inner: &Inner,
    identity: &str,
    edit: impl Fn(&mut QuotaSnapshot),
) -> Vec<(Uuid, QuotaSnapshot)> {
    inner
        .runtime
        .quotas
        .iter()
        .filter(|(_, q)| q.identity == identity)
        .map(|(&id, q)| {
            let mut next = q.clone();
            edit(&mut next);
            (id, next)
        })
        .collect()
}

// Stage just the affected routes. Publish the same set to readers only after
// the database has committed, under the existing admission lock.
fn persist(inner: &mut Inner, changes: Vec<(Uuid, QuotaSnapshot)>) -> Result<()> {
    persist_with(inner, changes, |_| Ok(()))
}

fn persist_with(
    inner: &mut Inner,
    changes: Vec<(Uuid, QuotaSnapshot)>,
    journal: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<()>,
) -> Result<()> {
    let tx = inner.db.transaction().map_err(storage)?;
    journal(&tx).map_err(storage)?;
    {
        let mut insert = tx
            .prepare_cached("INSERT OR REPLACE INTO account_quotas VALUES(?1,?2)")
            .map_err(storage)?;
        for (id, q) in &changes {
            let rows = insert
                .execute(rusqlite::params![id.to_string(), serde_json::to_string(q)?])
                .map_err(storage)?;
            if rows != 1 {
                return Err(storage(rusqlite::Error::QueryReturnedNoRows));
            }
        }
    }
    tx.commit().map_err(storage)?;
    inner.runtime.quotas.extend(changes);
    inner.changed.notify_waiters();
    Ok(())
}
pub(super) fn load(db: &rusqlite::Connection) -> Result<HashMap<Uuid, QuotaSnapshot>> {
    let mut stmt = db
        .prepare("SELECT account_id,document FROM account_quotas")
        .map_err(storage)?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(storage)?;
    let mut result = HashMap::new();
    for row in rows {
        let (id, doc) = row.map_err(storage)?;
        if let (Ok(id), Ok(mut value)) = (
            Uuid::parse_str(&id),
            serde_json::from_str::<QuotaSnapshot>(&doc),
        ) {
            value.verified = false;
            value.probe_request = None;
            result.insert(id, value);
        }
    }
    Ok(result)
}
pub(super) fn view(inner: &Inner, account: &AccountPolicy, batch: &mut UsageBatch) -> Value {
    let quota = current(inner, account);
    batch.capture(account.id, quota.map_or(&[], |q| q.windows.as_slice()));
    quota.map_or_else(|| json!({"status":"unknown","windows":[],"blocked":false,"stale":true}), |q| {
        // Keep retrying internal: cached evidence stays stale for scheduling and resets.
        let (status, error) = match q.status.as_str() {
            "retrying" if q.checked_at == 0 => ("unknown", None),
            "retrying" => ("supported", None),
            status => (status, q.error_code.as_deref()),
        };
        let resettable = q.verified && !q.identity.starts_with("account:") && !account.route.as_ref().is_some_and(|p| p.is_siwc());
        json!({"status":status,"checkedAt":if q.checked_at==0 {None}else{Some(q.checked_at)},"lastAttemptAt":q.attempted_at,"windows":q.windows,"errorCode":error,
            "credits":q.credits,"resetCredits":q.reset_credits,"resetContext":if resettable {Some(reset_context(account.id, &q.identity, &q.generation))}else{None},"blocked":q.blocked,"retryAt":q.retry_at,"stale":!q.verified || q.refresh_requested || q.status!="supported" || crate::now_ms().saturating_sub(q.checked_at)>300_000})
    })
}
impl Operations {
    pub(crate) fn require_reset_context(
        &self,
        id: Uuid,
        provider: &crate::provider::Provider,
        identity: &str,
        context: &str,
    ) -> Result<()> {
        let inner = self.inner.lock().unwrap();
        let generation = runtime::fingerprint(provider);
        let valid = !identity.starts_with("account:")
            && inner.runtime.quotas.get(&id).is_some_and(|q| {
                q.verified
                    && q.identity == identity
                    && q.generation == generation
                    && reset_context(id, identity, &generation) == context
            });
        if !valid {
            return Err(Error::new(
                "ROUTE_CHANGED",
                "账户身份或登录已变化，请刷新额度后重试。",
            ));
        }
        Ok(())
    }
    pub(crate) fn quota_identity(&self, id: Uuid, provider: &crate::provider::Provider) -> String {
        let inner = self.inner.lock().unwrap();
        inner
            .runtime
            .quotas
            .get(&id)
            .filter(|q| q.verified && q.generation == runtime::fingerprint(provider))
            .map(|q| q.identity.clone())
            .unwrap_or_else(|| format!("account:{id}"))
    }
    pub(crate) fn quota_read_failed(
        &self,
        id: Uuid,
        provider: &crate::provider::Provider,
        code: &str,
    ) -> Result<bool> {
        let mut inner = self.inner.lock().unwrap();
        let generation = runtime::fingerprint(provider);
        if !inner
            .settings
            .accounts
            .iter()
            .any(|a| a.id == id && a.route.as_ref().is_some_and(|p| p.same_route(provider)))
        {
            return Ok(false);
        }
        let mut q = inner
            .runtime
            .quotas
            .get(&id)
            .cloned()
            .unwrap_or_else(|| QuotaSnapshot {
                identity: format!("account:{id}"),
                generation: generation.clone(),
                ..Default::default()
            });
        if q.generation != generation {
            return Ok(false);
        }
        q.record_failure(code, crate::now_ms());
        let retrying = q.status == "retrying";
        persist(&mut inner, vec![(id, q)])?;
        Ok(retrying)
    }
    pub fn quota(&self, id: Uuid) -> Result<Value> {
        let inner = self.inner.lock().unwrap();
        let account = inner
            .settings
            .accounts
            .iter()
            .find(|a| a.id == id)
            .ok_or_else(|| Error::new("NOT_FOUND", "账户不存在。"))?;
        let mut batch = UsageBatch::default();
        let mut value = view(&inner, account, &mut batch);
        drop(inner);
        batch.fill(self, std::iter::once(&mut value));
        Ok(value)
    }
    // The refresh cooldown also applies to manual reads of disabled routes.
    pub(crate) fn last_quota_attempt(&self, id: Uuid) -> Option<u64> {
        let inner = self.inner.lock().unwrap();
        let account = inner.settings.accounts.iter().find(|a| a.id == id)?;
        current(&inner, account).map(|q| q.attempted_at)
    }

    pub(crate) fn quota_refresh_signal(&self) -> std::sync::Arc<tokio::sync::Notify> {
        self.inner.lock().unwrap().runtime.quota_refresh.clone()
    }

    pub(crate) fn requested_quota_refreshes(&self) -> Vec<Uuid> {
        let inner = self.inner.lock().unwrap();
        inner
            .settings
            .accounts
            .iter()
            .filter(|a| {
                a.enabled
                    && !a.deleting
                    && a.route.as_ref().is_some_and(|p| !p.is_siwc())
                    && current(&inner, a).is_some_and(|q| q.refresh_requested)
            })
            .map(|a| a.id)
            .collect()
    }

    // The maintenance loop needs only scheduling evidence, never display totals.
    pub(crate) fn quota_refresh_state(&self, id: Uuid) -> Option<Value> {
        let inner = self.inner.lock().unwrap();
        let account =
            inner.settings.accounts.iter().find(|a| {
                a.id == id && a.enabled && a.route.as_ref().is_some_and(|p| !p.is_siwc())
            })?;
        Some(
            current(&inner, account)
                .map(|q| {
                    json!({
                        "lastAttemptAt":q.attempted_at,"status":q.status,"errorCode":q.error_code,
                        "blocked":q.blocked,"retryAt":q.retry_at,
                        "refreshRequested":q.refresh_requested,"confirming":q.candidate_at.is_some()
                    })
                })
                .unwrap_or_default(),
        )
    }
    pub fn publish_quota(
        &self,
        id: Uuid,
        provider: &crate::provider::Provider,
        identity: String,
        result: Result<Vec<QuotaWindow>>,
    ) -> Result<()> {
        self.publish_quota_reading(
            id,
            provider,
            identity,
            result.map(|windows| QuotaReading {
                windows,
                ..Default::default()
            }),
        )
    }
    pub fn publish_quota_reading(
        &self,
        id: Uuid,
        provider: &crate::provider::Provider,
        identity: String,
        result: Result<QuotaReading>,
    ) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        let generation = runtime::fingerprint(provider);
        if !inner
            .settings
            .accounts
            .iter()
            .any(|a| a.id == id && a.route.as_ref().is_some_and(|p| p.same_route(provider)))
        {
            return Err(Error::new("ROUTE_CHANGED", "额度读取期间账户配置已变化。"));
        }
        if let Ok(reading) = &result {
            // Display metadata must never make an otherwise valid quota read fail.
            let _ = super::subscription::observe(
                &mut inner,
                id,
                provider,
                &identity,
                reading.plan_type.as_deref(),
                true,
            );
        }
        let now = crate::now_ms();
        let previous = inner
            .runtime
            .quotas
            .get(&id)
            .filter(|q| q.generation == generation);
        // Successful reads are mirrored to every peer. A new route must merge
        // its first notification against that same history, even after a failed read.
        let local = previous.filter(|q| q.identity == identity);
        let shared = inner
            .runtime
            .quotas
            .iter()
            .filter(|(peer, q)| **peer != id && q.identity == identity)
            .map(|(_, q)| q)
            .max_by_key(|q| (q.blocked, q.checked_at));
        let mut q = local.cloned().unwrap_or_else(|| QuotaSnapshot {
            identity: identity.clone(),
            generation,
            // Retry history and pending work belong to the reporting route.
            status: String::new(),
            refresh_requested: false,
            ..shared.cloned().unwrap_or_default()
        });
        // A route-local turn failure before identity discovery must also
        // survive the first read, unless a shared restriction already applies.
        let unconfirmed = previous.filter(|q| q.identity.starts_with("account:"));
        if !q.blocked
            && let Some(other) = shared
                .filter(|q| q.blocked)
                .or(unconfirmed.filter(|q| q.blocked))
        {
            q.blocked = true;
            q.workspace_blocked = other.workspace_blocked;
            q.retry_at = other.retry_at;
            q.probe_at = other.probe_at;
        }
        q.refresh_requested |= unconfirmed.is_some_and(|q| q.refresh_requested);
        q.verified = true;
        let refresh_satisfied = match result {
            Ok(reading) => {
                if reading.complete || reading.credits.is_some() {
                    q.credits = reading.credits;
                }
                if reading.complete || reading.reset_credits.is_some() {
                    q.reset_credits = reading.reset_credits;
                }
                let mut windows = reading.windows;
                if !reading.complete && !provider.is_siwc() {
                    windows.retain_mut(|w| accept_notification(w, &q.windows));
                }
                // Only incoming evidence can impose a new block or confirm recovery.
                let reached = windows.iter().any(|w| w.reached);
                let mut fresh_codex = windows.iter().any(|w| w.bucket == "codex")
                    && !windows
                        .iter()
                        .any(|w| w.bucket == "codex" && w.used_percent.is_none());
                for old in &q.windows {
                    if old.window.is_empty()
                        && windows
                            .iter()
                            .any(|w| w.bucket == old.bucket && !w.window.is_empty())
                    {
                        continue;
                    }
                    if !windows
                        .iter()
                        .any(|w| w.bucket == old.bucket && w.window == old.window)
                    {
                        if old.bucket == "codex" {
                            fresh_codex = false;
                        }
                        windows.push(old.clone());
                    }
                }
                // Rolling updates often omit spendControlReached and workspace
                // reasons. A low percentage alone cannot clear a workspace block.
                if q.workspace_blocked && !reading.complete {
                    fresh_codex = false;
                }
                // Partial updates must not postpone polling or make cached windows fresh.
                // SIWC has no independent quota reader.
                let refresh_satisfied = reading.complete || fresh_codex || provider.is_siwc();
                if refresh_satisfied {
                    q.refresh_requested = false;
                    q.attempted_at = now;
                    q.checked_at = now;
                }
                if refresh_satisfied || q.status.is_empty() {
                    q.status = "supported".into();
                    q.error_code = None;
                }
                if reached {
                    q.blocked = true;
                    q.workspace_blocked |= reading.workspace_blocked;
                    q.candidate_at = None;
                    q.retry_at = windows
                        .iter()
                        .filter(|w| w.reached)
                        .filter_map(|w| w.resets_at)
                        .max();
                } else if windows
                    .iter()
                    .any(|w| w.bucket == "codex" && !w.used_percent.is_some_and(|p| p < 100.0))
                {
                    q.candidate_at = None;
                    if q.blocked
                        && let Some(reset) = exhausted_reset(&windows, now)
                    {
                        q.retry_at = q.retry_at.max(Some(reset));
                    }
                } else if q.blocked && fresh_codex {
                    if q.candidate_at
                        .is_some_and(|t| now.saturating_sub(t) >= 30_000)
                    {
                        q.blocked = false;
                        q.workspace_blocked = false;
                        q.retry_at = None;
                        q.candidate_at = None;
                    } else {
                        q.candidate_at.get_or_insert(now);
                    }
                }
                q.windows = windows;
                refresh_satisfied
            }
            Err(e) => {
                // A failed setup may precede the first confirmed identity on this route.
                if let Some(previous) = unconfirmed {
                    q.status.clone_from(&previous.status);
                }
                q.record_failure(&e.code, now);
                // A failed connection says nothing about other routes to this identity.
                return persist(&mut inner, vec![(id, q)]);
            }
        };
        let mut changes = Vec::new();
        for (&peer, other) in &inner.runtime.quotas {
            if peer != id && other.identity == identity {
                let mut next = q.clone();
                next.generation.clone_from(&other.generation);
                next.verified = other.verified;
                if !refresh_satisfied {
                    // Each route keeps its own pending read and retry history.
                    next.refresh_requested = other.refresh_requested;
                    next.attempted_at = other.attempted_at;
                    next.checked_at = other.checked_at;
                    next.status.clone_from(&other.status);
                    next.error_code.clone_from(&other.error_code);
                }
                changes.push((peer, next));
            }
        }
        changes.push((id, q));
        persist(&mut inner, changes)
    }
    pub(crate) fn quota_success(&self, request: Uuid) {
        let mut inner = self.inner.lock().unwrap();
        if inner.active.get(&request).is_some_and(|a| a.stale_proxy) {
            return;
        }
        let identity = inner
            .runtime
            .quotas
            .values()
            .find(|q| q.blocked && q.probe_request == Some(request))
            .map(|q| q.identity.clone());
        if let Some(identity) = identity {
            let changes = identity_changes(&inner, &identity, |q| {
                q.blocked = false;
                q.workspace_blocked = false;
                q.refresh_requested = false;
                q.retry_at = None;
                q.candidate_at = None;
                q.probe_request = None;
            });
            if persist(&mut inner, changes).is_err() {
                inner.storage_healthy = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn provider() -> crate::provider::Provider {
        serde_json::from_value(json!({"id":"test","model":"test","baseUrl":"http://127.0.0.1:9/v1","auth":"none","forwardHeaders":[],"requiredHeaders":[],"mcpServers":[]})).unwrap()
    }
    fn fixture() -> (
        tempfile::TempDir,
        std::sync::Arc<Operations>,
        Uuid,
        crate::provider::Provider,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let ops = Operations::open(dir.path()).unwrap();
        let id = Uuid::new_v4();
        let p = provider();
        ops.register_accounts(&[(id, "test".into())]).unwrap();
        ops.set_inference_route(
            id,
            ops.snapshot()["revision"].as_u64().unwrap(),
            Some(p.clone()),
        )
        .unwrap();
        (dir, ops, id, p)
    }
    fn raw(percent: f64, reached: bool) -> Value {
        json!({"rateLimits":{"limitId":"codex","rateLimitReachedType":if reached {Some("rate_limit_reached")}else{None},"primary":{"usedPercent":percent,"windowDurationMins":300,"resetsAt":1}}})
    }
    #[test]
    fn first_transient_failure_keeps_stale_evidence_until_retry_or_recovery() {
        let (_dir, ops, id, p) = fixture();
        let publish = |result| {
            ops.publish_quota(id, &p, "identity".into(), result)
                .unwrap()
        };
        publish(normalize(&raw(100.0, true)));
        let cached = ops.quota(id).unwrap();
        publish(Err(Error::new("QUOTA_TIMEOUT", "timeout")));
        let pending = ops.quota(id).unwrap();
        assert_eq!(pending["status"], "supported");
        assert!(pending["errorCode"].is_null());
        assert_eq!(pending["stale"], true);
        assert_eq!(pending["blocked"], true);
        assert_eq!(pending["windows"], cached["windows"]);
        assert_eq!(pending["checkedAt"], cached["checkedAt"]);
        let state = ops.quota_refresh_state(id).unwrap();
        assert_eq!(state["status"], "retrying");
        assert_eq!(state["errorCode"], "QUOTA_TIMEOUT");
        assert_eq!(state["lastAttemptAt"], pending["lastAttemptAt"]);
        assert!(!ops.quota_read_failed(id, &p, "RPC_CLOSED").unwrap());
        let failed = ops.quota(id).unwrap();
        assert_eq!(failed["status"], "error");
        assert_eq!(failed["errorCode"], "RPC_CLOSED");
        assert_eq!(failed["blocked"], true);
        publish(Err(Error::new("QUOTA_TIMEOUT", "timeout")));
        assert_eq!(ops.quota(id).unwrap()["status"], "error");
        publish(normalize(&raw(100.0, true)));
        assert_eq!(ops.quota(id).unwrap()["stale"], false);
        publish(Err(Error::new("RPC_REMOTE", "remote")));
        assert_eq!(ops.quota_refresh_state(id).unwrap()["status"], "retrying");
        publish(normalize(&raw(100.0, true)));
        assert_eq!(ops.quota_refresh_state(id).unwrap()["status"], "supported");
        assert!(
            !ops.quota_read_failed(id, &p, "OAUTH_TOKEN_EXPIRED")
                .unwrap()
        );
        assert_eq!(ops.quota(id).unwrap()["status"], "error");
    }

    #[test]
    fn setup_timeout_before_first_read_counts_across_restart_and_identity_confirmation() {
        let (dir, ops, id, p) = fixture();
        assert!(ops.quota_read_failed(id, &p, "RPC_TIMEOUT").unwrap());
        let pending = ops.quota(id).unwrap();
        assert_eq!(pending["status"], "unknown");
        assert!(pending["checkedAt"].is_null());
        assert!(pending["errorCode"].is_null());
        drop(ops);
        let ops = Operations::open(dir.path()).unwrap();
        assert_eq!(ops.quota_refresh_state(id).unwrap()["status"], "retrying");
        ops.publish_quota(
            id,
            &p,
            "identity".into(),
            Err(Error::new("QUOTA_TIMEOUT", "timeout")),
        )
        .unwrap();
        assert_eq!(ops.quota(id).unwrap()["status"], "error");
        assert_eq!(ops.quota(id).unwrap()["errorCode"], "QUOTA_TIMEOUT");
    }

    #[test]
    fn display_totals_are_read_after_policy_capture_and_maintenance_skips_usage() {
        let (_dir, ops, id, p) = fixture();
        let second = Uuid::new_v4();
        ops.register_accounts(&[(id, "test".into()), (second, "second".into())])
            .unwrap();
        ops.set_inference_route(
            second,
            ops.snapshot()["revision"].as_u64().unwrap(),
            Some(p.clone()),
        )
        .unwrap();
        let now = crate::now_ms();
        let window = QuotaWindow {
            bucket: "codex".into(),
            window: "primary".into(),
            duration_mins: Some(60),
            resets_at: Some(now + 100_000),
            ..Default::default()
        };
        ops.publish_quota(second, &p, "second".into(), Ok(vec![window]))
            .unwrap();
        ops.inner.lock().unwrap().db.execute("INSERT INTO requests(id,account_id,started_at,kind,action,status,input_tokens,output_tokens) VALUES ('entry',?1,?2,'inference','responses','succeeded',120,40)", rusqlite::params![second.to_string(),now as i64]).unwrap();
        let snapshot = ops.snapshot();
        let account = snapshot["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["id"] == second.to_string())
            .unwrap();
        assert_eq!(account["quota"]["windows"][0]["usage"]["totalTokens"], 160);
        assert_eq!(
            ops.quota(second).unwrap()["windows"][0]["usage"]["totalTokens"],
            160
        );
        assert!(
            ops.quota(id).unwrap()["windows"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(ops.enabled_route_ids().contains(&second));
        let state = ops.quota_refresh_state(second).unwrap();
        assert_eq!(state["status"], "supported");
        assert!(state.get("windows").is_none());
    }
    #[test]
    fn default_model_changes_preserve_quota_identity_and_reset_context() {
        let (_dir, ops, id, mut p) = fixture();
        ops.publish_quota_reading(
            id,
            &p,
            "identity".into(),
            normalize_reading(&raw(20.0, false), true),
        )
        .unwrap();
        let context = ops.quota(id).unwrap()["resetContext"]
            .as_str()
            .unwrap()
            .to_owned();
        p.model = "new-native-default".into();
        ops.publish_quota_reading(
            id,
            &p,
            "identity".into(),
            normalize_reading(&raw(25.0, false), true),
        )
        .unwrap();
        ops.set_inference_route(
            id,
            ops.snapshot()["revision"].as_u64().unwrap(),
            Some(p.clone()),
        )
        .unwrap();
        assert_eq!(ops.quota(id).unwrap()["status"], "supported");
        ops.require_reset_context(id, &p, "identity", &context)
            .unwrap();
        p.auth = "different-identity".into();
        assert!(
            ops.require_reset_context(id, &p, "identity", &context)
                .is_err()
        );
        assert_eq!(
            ops.publish_quota_reading(
                id,
                &p,
                "identity".into(),
                normalize_reading(&raw(30.0, false), true)
            )
            .unwrap_err()
            .code,
            "ROUTE_CHANGED"
        );
    }

    #[test]
    fn benefits_follow_identity_and_partial_notifications_preserve_them() {
        let (_dir, ops, id, p) = fixture();
        let mut value = raw(20.0, false);
        value["rateLimits"]["credits"] = json!({"balance":"12.5","hasCredits":true});
        value["rateLimitResetCredits"] = json!({"availableCount":2,"credits":null});
        ops.publish_quota_reading(id, &p, "identity".into(), normalize_reading(&value, true))
            .unwrap();
        let view = ops.quota(id).unwrap();
        assert_eq!(view["credits"]["balance"], "12.5");
        let context = view["resetContext"].as_str().unwrap();
        assert!(
            ops.require_reset_context(id, &p, "identity", context)
                .is_ok()
        );
        assert!(
            ops.require_reset_context(id, &p, "different", context)
                .is_err()
        );
        ops.publish_quota_reading(
            id,
            &p,
            "identity".into(),
            normalize_reading(&raw(21.0, false), false),
        )
        .unwrap();
        assert_eq!(ops.quota(id).unwrap()["resetCredits"]["availableCount"], 2);
        ops.publish_quota_reading(
            id,
            &p,
            "different".into(),
            normalize_reading(&raw(22.0, false), false),
        )
        .unwrap();
        assert!(ops.quota(id).unwrap()["resetCredits"].is_null());
        assert!(
            ops.require_reset_context(id, &p, "different", context)
                .is_err()
        );
    }
    #[test]
    fn percentage_and_unknown_buckets_do_not_block() {
        assert!(!normalize(&raw(100.0, false)).unwrap()[0].reached);
        let mut value = raw(100.0, true);
        value["rateLimits"]["limitId"] = "other".into();
        assert!(!normalize(&value).unwrap()[0].reached);
        value = raw(100.0, true);
        value["rateLimits"]["credits"] = json!({"hasCredits":true});
        assert!(!normalize(&value).unwrap()[0].reached);
        assert!(normalize(&json!({})).is_err());
        assert_eq!(
            normalize(&raw(50.0, false)).unwrap()[0].resets_at,
            Some(1000)
        );
    }

    #[test]
    fn workspace_restrictions_survive_sparse_updates_and_require_two_full_reads() {
        let (dir, ops, id, p) = fixture();
        let mut blocked = raw(8.0, false);
        blocked["rateLimits"]["spendControlReached"] = json!(true);
        blocked["rateLimits"]["credits"] = json!({"unlimited":true});
        ops.publish_quota_reading(id, &p, "identity".into(), normalize_reading(&blocked, true))
            .unwrap();
        assert_eq!(ops.quota(id).unwrap()["blocked"], true);
        let mut named = blocked.clone();
        named["rateLimits"]["limitId"] = json!("other");
        assert!(!normalize(&named).unwrap()[0].reached);
        drop(ops);
        let ops = Operations::open(dir.path()).unwrap();
        let publish = |complete| {
            let mut update = raw(9.0, false);
            if complete {
                update["rateLimits"]["spendControlReached"] = json!(false);
            }
            ops.publish_quota_reading(
                id,
                &p,
                "identity".into(),
                normalize_reading(&update, complete),
            )
            .unwrap();
        };
        publish(false);
        assert_eq!(ops.quota_refresh_state(id).unwrap()["confirming"], false);
        publish(true);
        assert_eq!(ops.quota_refresh_state(id).unwrap()["confirming"], true);
        ops.inner
            .lock()
            .unwrap()
            .runtime
            .quotas
            .get_mut(&id)
            .unwrap()
            .candidate_at = Some(crate::now_ms() - 31_000);
        publish(false);
        assert_eq!(ops.quota(id).unwrap()["blocked"], true);
        publish(true);
        assert_eq!(ops.quota(id).unwrap()["blocked"], false);
    }

    #[test]
    fn turn_block_survives_first_identity_read_failure_and_recovers_on_two_fresh_reads() {
        let (dir, ops, id, p) = fixture();
        exhausted(&mut ops.inner.lock().unwrap(), id, &p);
        assert_eq!(ops.quota(id).unwrap()["status"], "unknown");
        assert_eq!(ops.requested_quota_refreshes(), vec![id]);
        drop(ops);
        let ops = Operations::open(dir.path()).unwrap();
        assert_eq!(ops.requested_quota_refreshes(), vec![id]);
        ops.publish_quota(
            id,
            &p,
            "identity".into(),
            Err(Error::new("QUOTA_TIMEOUT", "fixture")),
        )
        .unwrap();
        assert!(ops.requested_quota_refreshes().is_empty());
        assert_eq!(ops.quota(id).unwrap()["blocked"], true);
        let publish = |percent| {
            ops.publish_quota(id, &p, "identity".into(), normalize(&raw(percent, false)))
                .unwrap()
        };
        publish(100.0);
        assert_eq!(ops.quota_refresh_state(id).unwrap()["confirming"], false);
        publish(4.0);
        assert_eq!(ops.quota_refresh_state(id).unwrap()["confirming"], true);
        assert_eq!(ops.quota(id).unwrap()["blocked"], true);
        ops.inner
            .lock()
            .unwrap()
            .runtime
            .quotas
            .get_mut(&id)
            .unwrap()
            .candidate_at = Some(crate::now_ms() - 31_000);
        publish(5.0);
        assert_eq!(ops.quota(id).unwrap()["blocked"], false);
    }

    #[test]
    fn turn_block_is_shared_by_identity_and_keeps_existing_reset_evidence() {
        let (_dir, ops, id, p) = fixture();
        let peer = Uuid::new_v4();
        ops.register_accounts(&[(id, "test".into()), (peer, "peer".into())])
            .unwrap();
        ops.set_inference_route(
            peer,
            ops.snapshot()["revision"].as_u64().unwrap(),
            Some(p.clone()),
        )
        .unwrap();
        let reset = crate::now_ms() / 1000 + 7200;
        let mut reading = raw(100.0, true);
        reading["rateLimits"]["primary"]["resetsAt"] = json!(reset);
        for account in [id, peer] {
            ops.publish_quota(account, &p, "shared".into(), normalize(&raw(25.0, false)))
                .unwrap();
        }
        exhausted(&mut ops.inner.lock().unwrap(), id, &p);
        exhausted(&mut ops.inner.lock().unwrap(), peer, &p);
        assert_eq!(ops.requested_quota_refreshes(), vec![id]);
        assert_eq!(ops.quota(peer).unwrap()["blocked"], true);
        // A stream of unrelated updates must not keep restarting the read cooldown.
        assert!(ops.quota_read_failed(peer, &p, "RPC_TIMEOUT").unwrap());
        for (&route, q) in &mut ops.inner.lock().unwrap().runtime.quotas {
            q.attempted_at = if route == peer { 2 } else { 1 };
            q.checked_at = 1;
        }
        for account in [peer, id] {
            let mut partial = raw(20.0, false);
            partial["rateLimits"]["limitId"] = json!("other");
            ops.publish_quota(account, &p, "shared".into(), normalize(&partial))
                .unwrap();
            assert_eq!(ops.requested_quota_refreshes(), vec![id]);
            assert_eq!(ops.last_quota_attempt(id), Some(1));
            assert_eq!(ops.last_quota_attempt(peer), Some(2));
            assert_eq!(ops.quota_refresh_state(peer).unwrap()["status"], "retrying");
            assert_eq!(ops.quota(peer).unwrap()["checkedAt"], 1);
        }
        ops.publish_quota(id, &p, "shared".into(), normalize(&reading))
            .unwrap();
        assert!(ops.requested_quota_refreshes().is_empty());
        let mut percent_only = raw(100.0, false);
        percent_only["rateLimits"]["primary"]["resetsAt"] = json!(reset - 3600);
        ops.publish_quota(peer, &p, "shared".into(), normalize(&percent_only))
            .unwrap();
        exhausted(&mut ops.inner.lock().unwrap(), id, &p);
        for account in [id, peer] {
            let snapshot = ops.quota(account).unwrap();
            assert_eq!(snapshot["retryAt"], reset * 1000);
            assert_eq!(snapshot["windows"][0]["usedPercent"], 100.0);
        }
    }

    #[test]
    fn stale_or_incomplete_notifications_cannot_replace_a_known_window() {
        let (_dir, ops, id, p) = fixture();
        let publish = |primary: Value, complete| {
            ops.publish_quota_reading(
                id,
                &p,
                "identity".into(),
                normalize_reading(&json!({"rateLimits":{"primary":primary}}), complete),
            )
            .unwrap();
        };
        let reset = crate::now_ms() / 1000 + 7200;
        publish(
            json!({"usedPercent":100,"windowDurationMins":300,"resetsAt":reset}),
            true,
        );
        exhausted(&mut ops.inner.lock().unwrap(), id, &p);
        for primary in [
            json!({"usedPercent":3,"resetsAt":reset - 3600}),
            json!({"usedPercent":4}),
            json!({"resetsAt":reset}),
            json!({"resetsAt":reset + 3600}),
        ] {
            publish(primary, false);
            let q = ops.quota(id).unwrap();
            assert_eq!(q["windows"][0]["resetsAt"], reset * 1000);
            assert_eq!(q["windows"][0]["usedPercent"], 100.0);
            assert_eq!(ops.requested_quota_refreshes(), vec![id]);
            assert_eq!(ops.quota_refresh_state(id).unwrap()["confirming"], false);
        }
        publish(json!({"usedPercent":5,"resetsAt":reset}), false);
        assert_eq!(ops.quota(id).unwrap()["windows"][0]["durationMins"], 300);
        assert!(ops.requested_quota_refreshes().is_empty());
        assert_eq!(ops.quota_refresh_state(id).unwrap()["confirming"], true);
        // An explicit read may correct the previously reported reset boundary.
        publish(json!({"usedPercent":6,"resetsAt":reset - 60}), true);
        assert_eq!(
            ops.quota(id).unwrap()["windows"][0]["resetsAt"],
            (reset - 60) * 1000
        );
    }

    #[test]
    fn new_peer_cannot_confirm_recovery_with_partial_quota_notifications() {
        let (_dir, ops, id, p) = fixture();
        let peer = Uuid::new_v4();
        ops.register_accounts(&[(id, "test".into()), (peer, "peer".into())])
            .unwrap();
        ops.set_inference_route(peer, ops.settings_revision(), Some(p.clone()))
            .unwrap();
        let publish = |account, value: Value| {
            ops.publish_quota_reading(
                account,
                &p,
                "shared".into(),
                normalize_reading(&value, false),
            )
            .unwrap();
        };
        let reset = crate::now_ms() / 1000 + 3600;
        let both = |secondary| {
            let mut value = raw(10.0, false);
            value["rateLimits"]["secondary"] = json!({"usedPercent":secondary,"resetsAt":reset});
            value
        };
        publish(id, both(100.0));
        exhausted(&mut ops.inner.lock().unwrap(), id, &p);

        publish(peer, raw(11.0, false));
        assert_eq!(ops.requested_quota_refreshes(), vec![id]);
        for account in [id, peer] {
            let snapshot = ops.quota(account).unwrap();
            assert_eq!(snapshot["windows"][0]["usedPercent"], 11.0);
            assert_eq!(snapshot["windows"][1]["usedPercent"], 100.0);
            assert_eq!(snapshot["retryAt"], reset * 1000);
            assert_eq!(
                ops.quota_refresh_state(account).unwrap()["confirming"],
                false
            );
        }

        publish(peer, both(5.0));
        assert!(ops.requested_quota_refreshes().is_empty());
        for q in ops.inner.lock().unwrap().runtime.quotas.values_mut() {
            assert!(q.candidate_at.is_some());
            q.candidate_at = Some(crate::now_ms() - 31_000);
        }
        publish(peer, raw(12.0, false));
        for account in [id, peer] {
            assert_eq!(ops.quota(account).unwrap()["blocked"], true);
        }
        publish(id, both(6.0));
        for account in [id, peer] {
            assert_eq!(ops.quota(account).unwrap()["blocked"], false);
        }
    }

    #[test]
    fn evidence_survives_restart_and_requires_two_observations() {
        let (dir, ops, id, p) = fixture();
        ops.publish_quota(id, &p, "identity".into(), normalize(&raw(100.0, true)))
            .unwrap();
        drop(ops);
        let ops = Operations::open(dir.path()).unwrap();
        assert_eq!(ops.quota(id).unwrap()["blocked"], true);
        {
            let inner = ops.inner.lock().unwrap();
            assert!(!available(&inner, &inner.settings.accounts[0]));
        }
        ops.publish_quota(id, &p, "identity".into(), normalize(&raw(1.0, false)))
            .unwrap();
        assert_eq!(ops.quota(id).unwrap()["blocked"], true);
        ops.inner
            .lock()
            .unwrap()
            .runtime
            .quotas
            .get_mut(&id)
            .unwrap()
            .candidate_at = Some(crate::now_ms() - 31_000);
        ops.publish_quota(id, &p, "identity".into(), normalize(&raw(2.0, false)))
            .unwrap();
        assert_eq!(ops.quota(id).unwrap()["blocked"], false);
    }
    #[test]
    fn recovery_requires_fresh_codex_evidence_for_every_window() {
        let (_dir, ops, id, p) = fixture();
        let publish = |value: Value| {
            ops.publish_quota(id, &p, "identity".into(), normalize(&value))
                .unwrap()
        };
        let both = |percent, reached| {
            let mut value = raw(percent, reached);
            value["rateLimits"]["secondary"] = value["rateLimits"]["primary"].clone();
            value
        };
        publish(both(100.0, true));
        publish(both(5.0, false));
        ops.inner
            .lock()
            .unwrap()
            .runtime
            .quotas
            .get_mut(&id)
            .unwrap()
            .candidate_at = Some(crate::now_ms() - 31_000);
        publish(json!({"rateLimits":{"limitId":"other","primary":{"usedPercent":1.0}}}));
        assert_eq!(
            ops.quota(id).unwrap()["blocked"],
            true,
            "another bucket is not a second observation"
        );
        publish(raw(6.0, false));
        assert_eq!(
            ops.quota(id).unwrap()["blocked"],
            true,
            "a missing secondary window cannot confirm recovery"
        );
        publish(both(8.0, false));
        assert_eq!(ops.quota(id).unwrap()["blocked"], false);
    }

    #[test]
    fn quota_updates_commit_only_the_affected_routes_and_fail_atomically() {
        let (_dir, ops, id, p) = fixture();
        let same = Uuid::new_v4();
        let unrelated = Uuid::new_v4();
        ops.register_accounts(&[
            (id, "test".into()),
            (same, "same".into()),
            (unrelated, "other".into()),
        ])
        .unwrap();
        for (account, identity) in [(same, "identity"), (unrelated, "other")] {
            ops.set_inference_route(
                account,
                ops.snapshot()["revision"].as_u64().unwrap(),
                Some(p.clone()),
            )
            .unwrap();
            ops.publish_quota(account, &p, identity.into(), normalize(&raw(25.0, false)))
                .unwrap();
        }
        ops.publish_quota(id, &p, "identity".into(), normalize(&raw(25.0, false)))
            .unwrap();
        ops.inner.lock().unwrap().db.execute_batch(&format!(
            "CREATE TEMP TRIGGER reject_other BEFORE INSERT ON account_quotas WHEN NEW.account_id='{unrelated}' BEGIN SELECT RAISE(ABORT,'unrelated write'); END;"
        )).unwrap();
        ops.publish_quota(id, &p, "identity".into(), normalize(&raw(30.0, false)))
            .unwrap();
        assert_eq!(ops.quota(same).unwrap()["windows"][0]["usedPercent"], 30.0);
        assert_eq!(
            ops.quota(unrelated).unwrap()["windows"][0]["usedPercent"],
            25.0
        );
        ops.inner.lock().unwrap().db.execute_batch(&format!(
            "CREATE TEMP TRIGGER fail_peer BEFORE INSERT ON account_quotas WHEN NEW.account_id='{same}' BEGIN SELECT RAISE(ABORT,'rollback'); END;"
        )).unwrap();
        assert!(
            ops.publish_quota(id, &p, "identity".into(), normalize(&raw(100.0, true)))
                .is_err()
        );
        for account in [id, same] {
            assert_eq!(ops.quota(account).unwrap()["blocked"], false);
            assert_eq!(
                ops.quota(account).unwrap()["windows"][0]["usedPercent"],
                30.0
            );
        }
        assert!(ops.quota_read_failed(id, &p, "RPC_TIMEOUT").unwrap());
        assert_eq!(
            ops.quota_refresh_state(same).unwrap()["status"],
            "supported"
        );
    }

    #[test]
    fn shared_identity_probe_is_reserved_once_and_only_its_success_recovers() {
        let (_dir, ops, id, p) = fixture();
        let second = Uuid::new_v4();
        ops.register_accounts(&[(second, "second".into())]).unwrap();
        ops.set_inference_route(
            second,
            ops.snapshot()["revision"].as_u64().unwrap(),
            Some(p.clone()),
        )
        .unwrap();
        ops.publish_quota(id, &p, "same".into(), normalize(&raw(100.0, true)))
            .unwrap();
        ops.publish_quota(second, &p, "same".into(), normalize(&raw(100.0, true)))
            .unwrap();
        let request = Uuid::new_v4();
        {
            let mut inner = ops.inner.lock().unwrap();
            assert!(available(&inner, &inner.settings.accounts[0]));
            journal(&mut inner, Some(id), request, "INSERT INTO requests(id,started_at,kind,action,status) VALUES(?1,0,'inference','responses','running')", [request.to_string()]).unwrap();
            assert!(!available(&inner, &inner.settings.accounts[1]));
        }
        ops.quota_success(Uuid::new_v4());
        assert_eq!(ops.quota(id).unwrap()["blocked"], true);
        ops.quota_success(request);
        assert_eq!(ops.quota(second).unwrap()["blocked"], false);
        // An unrelated notification cannot reapply the pre-probe restriction.
        let other = json!({"rateLimits":{"limitId":"other","primary":{"usedPercent":3}}});
        ops.publish_quota(second, &p, "same".into(), normalize(&other))
            .unwrap();
        assert_eq!(ops.quota(id).unwrap()["blocked"], false);
    }
    #[test]
    fn credentials_and_unknown_data_cannot_reuse_or_clear_evidence() {
        let (_dir, ops, id, p) = fixture();
        ops.publish_quota(id, &p, "identity".into(), normalize(&raw(100.0, true)))
            .unwrap();
        ops.publish_quota(id, &p, "identity".into(), normalize(&json!({})))
            .unwrap();
        assert_eq!(ops.quota(id).unwrap()["blocked"], true);
        ops.invalidate_credentials(id).unwrap();
        assert_eq!(ops.quota(id).unwrap()["status"], "unknown");
        assert!(
            ops.publish_quota(id, &p, "identity".into(), normalize(&raw(100.0, true)))
                .is_err()
        );
    }

    #[test]
    fn failed_credential_reset_preserves_route_quota_and_subscription() {
        let (dir, ops, id, mut provider) = fixture();
        provider.id = "openai".into();
        provider.base_url = "https://chatgpt.com/backend-api".into();
        provider.auth = "native-chatgpt:fixture".into();
        ops.set_inference_route(
            id,
            ops.snapshot()["revision"].as_u64().unwrap(),
            Some(provider.clone()),
        )
        .unwrap();
        ops.publish_quota(
            id,
            &provider,
            "identity".into(),
            normalize(&raw(100.0, true)),
        )
        .unwrap();
        ops.observe_subscription(id, &provider, "identity", Some("plus"))
            .unwrap();
        let before = ops.snapshot()["revision"].as_u64().unwrap();
        let quota = ops.quota(id).unwrap();
        ops.inner.lock().unwrap().db.execute_batch("CREATE TRIGGER reject_quota_delete BEFORE DELETE ON account_quotas BEGIN SELECT RAISE(ABORT, 'fixture'); END;").unwrap();
        assert_eq!(
            ops.invalidate_credentials(id).unwrap_err().code,
            "OPERATIONS_STORAGE"
        );
        assert_eq!(ops.configured_provider(id), Some(provider.clone()));
        assert_eq!(ops.snapshot()["revision"], before);
        assert_eq!(ops.quota(id).unwrap(), quota);
        assert!(
            ops.inner
                .lock()
                .unwrap()
                .runtime
                .subscriptions
                .contains_key(&id)
        );
        drop(ops);
        let reopened = Operations::open(dir.path()).unwrap();
        assert_eq!(reopened.configured_provider(id), Some(provider));
        assert_eq!(reopened.snapshot()["revision"], before);
        assert_eq!(reopened.quota(id).unwrap()["blocked"], true);
        assert!(
            reopened
                .inner
                .lock()
                .unwrap()
                .runtime
                .subscriptions
                .contains_key(&id)
        );
        reopened
            .inner
            .lock()
            .unwrap()
            .db
            .execute_batch("DROP TRIGGER reject_quota_delete;")
            .unwrap();
        reopened.invalidate_credentials(id).unwrap();
        let inner = reopened.inner.lock().unwrap();
        assert!(inner.settings.accounts[0].route.is_none());
        assert!(!inner.runtime.quotas.contains_key(&id));
        assert!(!inner.runtime.subscriptions.contains_key(&id));
    }

    #[test]
    fn deletion_rolls_back_quota_cleanup_and_readded_identity_starts_fresh() {
        let (dir, ops, id, p) = fixture();
        ops.publish_quota(id, &p, "same".into(), normalize(&raw(100.0, true)))
            .unwrap();
        ops.set_reset_automation(id, true, 1).unwrap();
        ops.begin_account_delete(id, ops.settings_revision())
            .unwrap();
        ops.inner.lock().unwrap().db.execute_batch("CREATE TEMP TRIGGER fail_reset_delete BEFORE DELETE ON account_reset_automation BEGIN SELECT RAISE(ABORT,'fixture'); END;").unwrap();
        assert_eq!(
            ops.finish_account_delete(id).unwrap_err().code,
            "OPERATIONS_STORAGE"
        );
        assert!(ops.inner.lock().unwrap().runtime.quotas.contains_key(&id));
        assert!(ops.reset_automation(id).unwrap().enabled);
        ops.inner
            .lock()
            .unwrap()
            .db
            .execute_batch("DROP TRIGGER fail_reset_delete")
            .unwrap();
        ops.finish_account_delete(id).unwrap();
        assert!(!ops.inner.lock().unwrap().runtime.quotas.contains_key(&id));
        drop(ops);
        let ops = Operations::open(dir.path()).unwrap();
        for table in ["account_quotas", "account_reset_automation"] {
            assert_eq!(
                ops.inner
                    .lock()
                    .unwrap()
                    .db
                    .query_row(
                        &format!("SELECT count(*) FROM {table} WHERE account_id=?1"),
                        [id.to_string()],
                        |r| r.get::<_, i64>(0)
                    )
                    .unwrap(),
                0
            );
        }
        let next = Uuid::new_v4();
        ops.register_accounts(&[(next, "new".into())]).unwrap();
        ops.set_inference_route(next, ops.settings_revision(), Some(p.clone()))
            .unwrap();
        ops.publish_quota(next, &p, "same".into(), normalize(&raw(1.0, false)))
            .unwrap();
        assert_eq!(ops.quota(next).unwrap()["blocked"], false);
    }

    #[tokio::test]
    async fn failed_probe_claim_never_activates_immediate_or_queued_requests() {
        use crate::operations::{DEFAULT_GROUP, RoutingRequest};
        for (queued, failure) in [
            (false, "ABORT,'probe failure'"),
            (true, "ABORT,'probe failure'"),
            (false, "IGNORE"),
            (true, "IGNORE"),
        ] {
            let (_dir, ops, id, p) = fixture();
            let key = ops
                .create_api_key(
                    serde_json::from_value(json!({"name":"caller","groupIds":[DEFAULT_GROUP]}))
                        .unwrap(),
                )
                .unwrap();
            let access = ops.authenticate_api_key(&key.secret).unwrap();
            ops.set_global(ops.settings_revision(), 1).unwrap();
            let held = queued.then(|| ops.begin(None, None, "diagnostic", "hold", true).unwrap());
            ops.publish_quota(id, &p, "same".into(), normalize(&raw(100.0, true)))
                .unwrap();
            ops.inner.lock().unwrap().db.execute_batch(&format!(
                "CREATE TEMP TRIGGER fail_probe BEFORE INSERT ON account_quotas BEGIN SELECT RAISE({failure}); END;"
            )).unwrap();
            let request_id = Uuid::new_v4();
            let acquire = ops.acquire_inference(
                &access,
                RoutingRequest {
                    id: request_id,
                    model: "test".into(),
                    ..Default::default()
                },
            );
            tokio::pin!(acquire);
            if queued {
                assert!(futures_util::poll!(&mut acquire).is_pending());
                assert_eq!(ops.snapshot()["queued"], 1);
            }
            drop(held);
            assert!(matches!(acquire.await, Err(error) if error.code=="OPERATIONS_STORAGE"));
            let inner = ops.inner.lock().unwrap();
            assert!(!inner.storage_healthy);
            assert!(inner.active.is_empty() && inner.pending.is_empty());
            assert!(inner.runtime.quotas[&id].probe_request.is_none());
            assert_eq!(inner.db.query_row("SELECT COUNT(*) FROM requests WHERE id=?1 AND status IN ('running','queued')",[request_id.to_string()], |r|r.get::<_,i64>(0)).unwrap(),0);
            if queued {
                assert_eq!(
                    inner
                        .db
                        .query_row(
                            "SELECT error_code FROM requests WHERE id=?1",
                            [request_id.to_string()],
                            |r| r.get::<_, String>(0)
                        )
                        .unwrap(),
                    "OPERATIONS_STORAGE"
                );
            }
        }
    }
}

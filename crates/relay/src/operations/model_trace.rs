//! ModelTrace evidence is advisory. It can optionally exclude warned accounts
//! from automatic API-key routing, while leaving activation, isolation and scores unchanged.
use super::{AccountPolicy, DESKTOP_ACCOUNT, Inner, Lease, Operations, Settings, runtime, storage};
use crate::{
    error::{Error, Result},
    model_trace::{Bundle, Score},
    now_ms,
};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Arc};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

mod updates;
pub(crate) use updates::Update;
pub(super) use updates::settings_view;

#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Schedule {
    pub enabled: bool,
    interval_hours: u32,
    pub model: String,
    #[serde(default = "default_effort")]
    reasoning_effort: Option<String>,
}
fn default_effort() -> Option<String> {
    Some("low".into())
}
impl Schedule {
    fn valid_effort(&self) -> bool {
        matches!(
            self.reasoning_effort.as_deref(),
            None | Some("low" | "medium" | "high" | "xhigh" | "max")
        )
    }

    // Only normalize stored settings. Reject unsupported levels on new edits
    // and keep historical reports as originally recorded.
    pub(super) fn stored<'de, D: serde::Deserializer<'de>>(
        d: D,
    ) -> std::result::Result<Self, D::Error> {
        let mut schedule = Self::deserialize(d)?;
        if !schedule.valid_effort() {
            schedule.reasoning_effort = default_effort();
        }
        Ok(schedule)
    }
}
impl Default for Schedule {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_hours: 24,
            model: "gpt-6.3-astra".into(),
            reasoning_effort: default_effort(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Report {
    model: String,
    reasoning_effort: Option<String>,
    checked_at: u64,
    automatic: bool,
    revision: String,
    score: Option<Score>,
    error_code: Option<String>,
}

#[derive(Default, Serialize, Deserialize, Clone)]
struct Evidence {
    latest: Option<Report>,
    #[serde(default)]
    checked: HashMap<String, u64>,
    warnings: Vec<Report>,
}
impl Evidence {
    fn record(&mut self, report: Report) {
        if let Some(accepted) = report.score.as_ref().and_then(|s| s.accepted.as_ref()) {
            self.warnings.retain(|r| r.model != report.model);
            if accepted != &report.model {
                self.warnings.push(report.clone());
            }
        }
        self.checked.insert(report.model.clone(), report.checked_at);
        self.latest = Some(report);
    }
}

struct Running {
    revision: String,
    model: String,
    reasoning_effort: Option<String>,
    automatic: bool,
    round: usize,
    cancel: CancellationToken,
}
// Absent until the account actually becomes ready. Never persist this state:
// a new service process must check restored accounts even with fresh evidence.
#[derive(Clone, Copy, PartialEq)]
enum Startup {
    Pending,
    Handled,
    // The administrator cancelled this scheduled model. Its next interval
    // starts here without replacing evidence or disabling manual probes.
    Deferred(u64),
}
#[derive(Default)]
pub(super) struct State {
    startup: HashMap<Uuid, Startup>,
    wake: Arc<Notify>,
    pub(super) waiting_for_capacity: bool,
    updates: updates::State,
    running: HashMap<Uuid, Running>,
    reports: HashMap<Uuid, Evidence>,
}
impl State {
    pub(super) fn has_warning(&self, id: Uuid) -> bool {
        self.reports
            .get(&id)
            .is_some_and(|evidence| !evidence.warnings.is_empty())
    }

    pub(super) fn validate_schedule(&self, config: &Schedule) -> Result<()> {
        if !config.valid_effort() {
            return Err(Error::new("INVALID_INPUT", "请选择有效的检测推理等级。"));
        }
        if !(1..=720).contains(&config.interval_hours)
            || !self.updates.active.models.contains(&config.model)
        {
            return Err(Error::new(
                "INVALID_INPUT",
                "请选择指纹库内的模型及 1–720 小时的检测间隔。",
            ));
        }
        Ok(())
    }

    pub(super) fn capacity_changed(&self) {
        if self.waiting_for_capacity {
            self.wake.notify_one();
        }
    }

    pub(super) fn load(db: &Connection) -> Result<Self> {
        let mut result = Self {
            updates: updates::State::load(db)?,
            ..Self::default()
        };
        let mut stmt = db
            .prepare("SELECT account_id,document FROM account_model_trace")
            .map_err(storage)?;
        for row in stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(storage)?
        {
            let (id, doc) = row.map_err(storage)?;
            let id = Uuid::parse_str(&id)
                .map_err(|_| Error::new("OPERATIONS_STORAGE", "检测账户 ID 无效。"))?;
            result.reports.insert(id, serde_json::from_str(&doc)?);
        }
        Ok(result)
    }
    pub(super) fn view(&self, id: Uuid) -> Value {
        let running = self.running.get(&id).map(|r| {
            json!({
                "model":r.model,"reasoningEffort":r.reasoning_effort,
                "revision":r.revision,"automatic":r.automatic,"round":r.round
            })
        });
        let report = self
            .reports
            .get(&id)
            .map(|r| json!({"latest":r.latest,"warnings":r.warnings}));
        json!({"running":running,"report":report})
    }
    pub(super) fn removed(&self, old: &Settings, next: &Settings) -> Vec<Uuid> {
        old.accounts
            .iter()
            .filter(|a| {
                self.reports.contains_key(&a.id) && !next.accounts.iter().any(|b| same_target(a, b))
            })
            .map(|a| a.id)
            .collect()
    }
    pub(super) fn invalidate(&mut self, old: &Settings, next: &Settings, removed: Vec<Uuid>) {
        // A settings change can raise the account or global limit.
        self.capacity_changed();
        for id in removed {
            self.reports.remove(&id);
        }
        self.startup.retain(|id, startup| {
            if next.model_trace.model != old.model_trace.model
                || (!next.model_trace.enabled && *startup == Startup::Pending)
            {
                *startup = Startup::Handled;
            }
            next.accounts
                .iter()
                .any(|a| a.id == *id && a.enabled && !a.deleting && a.route.is_some())
        });
        // An effort-only edit takes effect on the next run. Never mix levels
        // within the three samples or cancel a paid request for this edit.
        let plan_changed = old.model_trace.enabled != next.model_trace.enabled
            || old.model_trace.model != next.model_trace.model
            || old.model_trace.interval_hours != next.model_trace.interval_hours;
        for (id, run) in &self.running {
            let valid = old.accounts.iter().find(|a| a.id == *id).is_some_and(|a| {
                next.accounts
                    .iter()
                    .any(|b| same_target(a, b) && permitted(next, b, &run.model))
            });
            if !valid || (run.automatic && plan_changed) {
                run.cancel.cancel();
            }
        }
    }
}
fn same_target(a: &AccountPolicy, b: &AccountPolicy) -> bool {
    a.id == b.id
        && a.proxy == b.proxy
        && a.route
            .as_ref()
            .zip(b.route.as_ref())
            .is_some_and(|(p, q)| p.same_route(q))
}
fn permitted(settings: &Settings, a: &AccountPolicy, model: &str) -> bool {
    a.id != DESKTOP_ACCOUNT
        && a.enabled
        && !a.deleting
        && a.route.is_some()
        && allowed_group(settings, a, model).is_some()
}
fn allowed_group(settings: &Settings, a: &AccountPolicy, model: &str) -> Option<Uuid> {
    settings
        .groups
        .iter()
        .find(|g| {
            g.enabled
                && a.belongs_to(g.id)
                && (g.models.is_empty() || g.models.iter().any(|m| m == model))
                && !g.denied_models.iter().any(|m| m == model)
        })
        .map(|g| g.id)
}
fn eligible(inner: &Inner, a: &AccountPolicy, model: &str) -> bool {
    permitted(&inner.settings, a, model)
        && !inner.native_paused(a.id)
        && !inner.proxy_changes.contains_key(&a.id)
        && runtime::available(inner, a, Some(model))
}
fn due(inner: &Inner, a: &AccountPolicy) -> bool {
    // An experimental ChatGPT plan registration never opts into background paid turns.
    if a.route.as_ref().is_some_and(|p| p.is_siwc()) {
        return false;
    }
    let config = &inner.settings.model_trace;
    let trace = &inner.runtime.model_trace;
    let Some(startup) = trace.startup.get(&a.id) else {
        return false;
    };
    let last = match startup {
        Startup::Pending => None,
        Startup::Deferred(at) => Some(*at),
        Startup::Handled => trace
            .reports
            .get(&a.id)
            .and_then(|r| r.checked.get(&config.model).copied()),
    };
    config.enabled
        && !trace.running.contains_key(&a.id)
        && last.is_none_or(|at| {
            now_ms().saturating_sub(at) >= u64::from(config.interval_hours) * 3_600_000
        })
        && eligible(inner, a, &config.model)
}

pub(super) struct Probe {
    pub model: String,
    pub reasoning_effort: Option<String>,
    pub group: Uuid,
    pub automatic: bool,
}

// Recheck the target for each probe under the same lock as shared-slot admission.
pub(super) fn admission(inner: &Inner, id: Option<Uuid>) -> Result<Probe> {
    let a = inner
        .settings
        .accounts
        .iter()
        .find(|a| Some(a.id) == id)
        .ok_or_else(|| Error::new("NOT_FOUND", "账户不存在。"))?;
    let run = inner
        .runtime
        .model_trace
        .running
        .get(&a.id)
        .ok_or_else(|| Error::new("REQUEST_CANCELLED", "检测已结束。"))?;
    if run.cancel.is_cancelled() || !eligible(inner, a, &run.model) {
        return Err(Error::new("REQUEST_CANCELLED", "检测已停止或账户不可用。"));
    }
    Ok(Probe {
        model: run.model.clone(),
        reasoning_effort: run.reasoning_effort.clone(),
        group: allowed_group(&inner.settings, a, &run.model).unwrap(),
        automatic: run.automatic,
    })
}

impl Operations {
    pub(crate) fn trace_signal(&self) -> Arc<Notify> {
        self.inner.lock().unwrap().runtime.model_trace.wake.clone()
    }

    // Called after startup leases have settled. Repeated readiness observations
    // (including the 30-second standby sweep) do not trigger more paid probes.
    pub(crate) fn trace_account_ready(&self, id: Uuid, restarted: bool) {
        let mut inner = self.inner.lock().unwrap();
        if inner.draining || (!restarted && inner.runtime.model_trace.startup.contains_key(&id)) {
            return;
        }
        let Some(account) = inner.settings.accounts.iter().find(|a| a.id == id) else {
            return;
        };
        if !account.enabled || account.deleting || account.route.is_none() || id == DESKTOP_ACCOUNT
        {
            return;
        }
        let config = &inner.settings.model_trace;
        let pending = config.enabled
            && !inner
                .runtime
                .model_trace
                .running
                .get(&id)
                .is_some_and(|r| r.model == config.model && !r.cancel.is_cancelled());
        let trace = &mut inner.runtime.model_trace;
        if pending {
            trace.startup.insert(id, Startup::Pending);
            trace.wake.notify_one();
        } else {
            trace.startup.insert(id, Startup::Handled);
        }
    }

    pub(crate) fn trace_account_stopped(&self, id: Uuid) {
        let mut inner = self.inner.lock().unwrap();
        let trace = &mut inner.runtime.model_trace;
        trace.startup.remove(&id);
        if let Some(run) = trace.running.get(&id).filter(|r| r.automatic) {
            run.cancel.cancel();
        }
    }

    pub(crate) fn set_model_trace(
        &self,
        revision: u64,
        config: Schedule,
        auto_update: bool,
    ) -> Result<()> {
        self.set_connection(super::ConnectionInput {
            revision,
            schedule: Some(config),
            auto_update: Some(auto_update),
            ..Default::default()
        })
    }
    pub(crate) fn trace_due(&self) -> Vec<(Uuid, String)> {
        let mut inner = self.inner.lock().unwrap();
        inner.runtime.model_trace.waiting_for_capacity = false;
        let config = &inner.settings.model_trace;
        if !config.enabled
            || inner.draining
            || !inner.storage_healthy
            || !inner
                .runtime
                .model_trace
                .updates
                .active
                .models
                .contains(&config.model)
        {
            return vec![];
        }
        let mut candidates = inner
            .settings
            .accounts
            .iter()
            .filter(|a| due(&inner, a))
            .peekable();
        if candidates.peek().is_none() {
            return vec![];
        }
        if Self::global_full(&inner) || Self::first_eligible(&inner).is_some() {
            inner.runtime.model_trace.waiting_for_capacity = true;
            return vec![];
        }
        let mut ready = Vec::new();
        let mut deferred = false;
        for a in candidates {
            if Self::shared_account_slot_available(&inner, a) {
                ready.push((a.id, config.model.clone()));
            } else {
                deferred = true;
            }
        }
        inner.runtime.model_trace.waiting_for_capacity = deferred;
        ready
    }
    pub(crate) fn trace_start(
        self: &Arc<Self>,
        id: Uuid,
        model: String,
        automatic: bool,
        cancel: CancellationToken,
    ) -> Result<Run> {
        let mut inner = self.inner.lock().unwrap();
        let bundle = inner.runtime.model_trace.updates.active.clone();
        if !bundle.models.contains(&model) {
            return Err(Error::new("INVALID_INPUT", "目标模型不在 GPT 指纹库中。"));
        }
        if inner.runtime.model_trace.running.contains_key(&id) {
            return Err(Error::new("BUSY", "该账户正在检测中。"));
        }
        let a = inner
            .settings
            .accounts
            .iter()
            .find(|a| a.id == id)
            .ok_or_else(|| Error::new("NOT_FOUND", "账户不存在。"))?;
        if !eligible(&inner, a, &model)
            || (automatic && (model != inner.settings.model_trace.model || !due(&inner, a)))
        {
            return Err(Error::new(
                "ROUTE_DISABLED",
                "账户或目标模型暂不可用，请检查分组授权、额度和接入状态。",
            ));
        }
        let reasoning_effort = inner.settings.model_trace.reasoning_effort.clone();
        inner.runtime.model_trace.running.insert(
            id,
            Running {
                revision: bundle.revision().into(),
                model: model.clone(),
                reasoning_effort: reasoning_effort.clone(),
                automatic,
                round: 1,
                cancel: cancel.clone(),
            },
        );
        Ok(Run {
            bundle,
            ops: self.clone(),
            id,
            model,
            reasoning_effort,
            automatic,
            cancel,
        })
    }
    pub(crate) fn cancel_trace(&self, id: Uuid) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        let run = inner
            .runtime
            .model_trace
            .running
            .get(&id)
            .ok_or_else(|| Error::new("NOT_FOUND", "该账户没有运行中的检测。"))?;
        let defer = !run.cancel.is_cancelled() && run.model == inner.settings.model_trace.model;
        run.cancel.cancel();
        if defer && let Some(startup) = inner.runtime.model_trace.startup.get_mut(&id) {
            *startup = Startup::Deferred(now_ms());
        }
        Ok(())
    }
}

/// Own the per-account reservation even between requests and during local scoring.
pub(crate) struct Run {
    pub bundle: Arc<Bundle>,
    ops: Arc<Operations>,
    pub id: Uuid,
    pub model: String,
    pub reasoning_effort: Option<String>,
    automatic: bool,
    pub cancel: CancellationToken,
}
impl Drop for Run {
    fn drop(&mut self) {
        self.ops
            .inner
            .lock()
            .unwrap()
            .runtime
            .model_trace
            .running
            .remove(&self.id);
    }
}
impl Run {
    pub(crate) fn lease(&self, round: usize) -> Result<Lease> {
        {
            let mut inner = self.ops.inner.lock().unwrap();
            inner
                .runtime
                .model_trace
                .running
                .get_mut(&self.id)
                .unwrap()
                .round = round;
        }
        let lease = self
            .ops
            .begin(Some(self.id), None, "diagnostic", "model_trace", true)?;
        // Leave the startup request pending if capacity was lost before admission.
        // A manual probe for this target also satisfies the startup request.
        if round == 1 {
            let mut inner = self.ops.inner.lock().unwrap();
            if !self.cancel.is_cancelled()
                && inner.settings.model_trace.model == self.model
                && let Some(startup) = inner.runtime.model_trace.startup.get_mut(&self.id)
            {
                *startup = Startup::Handled;
            }
        }
        Ok(lease)
    }
    // Between probes, clients may have taken the released slot. Wait only for
    // admission of the next unsent question, never retry a submitted request.
    pub(crate) async fn next_lease(&self, round: usize) -> Result<Lease> {
        if !self.automatic {
            return self.lease(round);
        }
        let seconds = self
            .ops
            .inner
            .lock()
            .unwrap()
            .settings
            .queue_timeout_seconds;
        let deadline = tokio::time::sleep(std::time::Duration::from_secs(seconds.into()));
        tokio::pin!(deadline);
        loop {
            let idle = self.ops.idle.notified();
            let changed = self.ops.changed.notified();
            match self.lease(round) {
                Err(error) if error.code == "CONCURRENCY_LIMIT" => (),
                result => return result,
            }
            tokio::select! {
                biased;
                _ = self.cancel.cancelled() => return Err(Error::new("REQUEST_CANCELLED", "检测已取消。")),
                _ = &mut deadline => return Err(Error::new("QUEUE_TIMEOUT", "等待检测并发名额超时。")),
                _ = idle => (),
                _ = changed => (),
            }
        }
    }
    pub(crate) fn finish(&self, outcome: Result<Score>) -> Result<()> {
        let mut inner = self.ops.inner.lock().unwrap();
        if self.cancel.is_cancelled() {
            return Ok(());
        }
        let mut next = inner
            .runtime
            .model_trace
            .reports
            .get(&self.id)
            .cloned()
            .unwrap_or_default();
        next.record(Report {
            model: self.model.clone(),
            reasoning_effort: self.reasoning_effort.clone(),
            automatic: self.automatic,
            revision: self.bundle.revision().into(),
            checked_at: now_ms(),
            error_code: outcome.as_ref().err().map(|e| e.code.clone()),
            score: outcome.ok(),
        });
        let saved=inner.db.execute(
            "INSERT INTO account_model_trace VALUES(?1,?2) ON CONFLICT(account_id) DO UPDATE SET document=excluded.document",
            rusqlite::params![self.id.to_string(),serde_json::to_string(&next)?],
        );
        if saved.is_err() {
            inner.storage_healthy = false;
        }
        saved.map_err(storage)?;
        let was_warned = inner.runtime.model_trace.has_warning(self.id);
        inner.runtime.model_trace.reports.insert(self.id, next);
        // A warning change can also affect continuations bound to a sibling.
        if inner.settings.model_trace_skip_degraded
            && was_warned != inner.runtime.model_trace.has_warning(self.id)
        {
            inner.changed.notify_waiters();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;

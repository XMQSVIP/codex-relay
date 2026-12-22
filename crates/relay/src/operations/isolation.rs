//! Temporary scheduling exclusions. Only structured failures of admitted client
//! requests count. All changes happen under the same lock as lease settlement.
use super::{Inner, Lease, Operations, Settings};
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Duration};
use tokio::time::Instant;
use uuid::Uuid;

#[derive(Default)]
pub(super) struct State {
    consecutive: u32,
    stopped: Option<Stop>,
    models: BTreeMap<String, Instant>,
}

struct Stop {
    reason: &'static str,
    until: Instant,
    probe: Option<Uuid>,
}

pub(super) fn invalidate(inner: &mut Inner, next: &Settings) {
    inner.runtime.isolation.retain(|id, _| {
        let before = inner.settings.accounts.iter().find(|a| a.id == *id);
        let after = next.accounts.iter().find(|a| a.id == *id);
        before.zip(after).is_some_and(|(a, b)| {
            a.proxy == b.proxy
                && a.route
                    .as_ref()
                    .zip(b.route.as_ref())
                    .is_some_and(|(old, new)| old.same_route(new))
        })
    });
}

impl State {
    pub(super) fn stop(&self) -> Option<(Instant, &'static str)> {
        self.stopped.as_ref().map(|s| (s.until, s.reason))
    }

    pub(super) fn timed(&self) -> bool {
        let now = Instant::now();
        self.stopped.as_ref().is_some_and(|s| s.until > now)
            || self.models.values().any(|until| *until > now)
    }

    pub(super) fn models(&self, now: Instant) -> Vec<Value> {
        self.models.iter().filter(|(_, until)| **until > now)
            .map(|(model,until)| json!({"model":model, "retryAt":crate::now_ms()+until.duration_since(now).as_millis() as u64})).collect()
    }

    pub(super) fn until(&self, model: Option<&str>) -> Option<Instant> {
        self.stopped
            .as_ref()
            .map(|s| s.until)
            .max(model.and_then(|m| self.models.get(m)).copied())
    }

    pub(super) fn available(&self, inner: &Inner, id: Uuid, model: Option<&str>) -> bool {
        self.until(model)
            .is_none_or(|until| until <= Instant::now())
            && self.stopped.as_ref().is_none_or(|s| {
                s.probe.is_none() && Operations::active_count(inner, Some(id), None) == 0
            })
    }
}

pub(super) fn claim(inner: &mut Inner, id: Option<Uuid>, request: Uuid) {
    if let Some(stop) = id
        .and_then(|id| inner.runtime.isolation.get_mut(&id))
        .and_then(|state| state.stopped.as_mut())
    {
        stop.probe = Some(request);
    }
}

pub(super) fn finished(
    inner: &mut Inner,
    id: Uuid,
    lease: &Lease,
    success: bool,
    code: Option<&str>,
) {
    let transient = matches!(
        code,
        Some("UPSTREAM_UNAVAILABLE" | "UPSTREAM_TIMEOUT" | "UPSTREAM_CONNECTION_FAILED")
    );
    let permanent = match code {
        Some("UPSTREAM_ACCOUNT_DISABLED") => Some(("UPSTREAM_ACCOUNT_DISABLED", 3600)),
        Some("UPSTREAM_AUTH_FAILED") => Some(("UPSTREAM_AUTH_FAILED", 300)),
        Some("OAUTH_TOKEN_EXPIRED") => Some(("OAUTH_TOKEN_EXPIRED", 300)),
        Some("OAUTH_NOT_SIGNED_IN") => Some(("OAUTH_NOT_SIGNED_IN", 300)),
        _ => None,
    };
    let denied = code == Some("UPSTREAM_MODEL_DENIED");
    if !transient && permanent.is_none() && !denied && !inner.runtime.isolation.contains_key(&id) {
        return;
    }
    let state = inner.runtime.isolation.entry(id).or_default();
    let now = Instant::now();
    state.models.retain(|_, until| *until > now);
    let probe = state
        .stopped
        .as_ref()
        .is_some_and(|s| s.probe == Some(lease.id));
    if probe {
        if success {
            state.stopped = None;
        } else if let Some(stop) = &mut state.stopped {
            stop.probe = None;
        }
    }
    let mut stop = permanent;
    if success {
        state.consecutive = 0;
    } else if transient {
        state.consecutive = state.consecutive.saturating_add(1);
        if probe || state.consecutive >= 3 {
            let reason = match code {
                Some("UPSTREAM_TIMEOUT") => "UPSTREAM_TIMEOUT",
                Some("UPSTREAM_CONNECTION_FAILED") => "UPSTREAM_CONNECTION_FAILED",
                _ => "UPSTREAM_UNAVAILABLE",
            };
            stop = Some((reason, 30));
        }
    }
    if denied && let Some(model) = &lease.model {
        // Model names are client input; bound per-account memory.
        if state.models.len() >= 64
            && !state.models.contains_key(model)
            && let Some(oldest) = state
                .models
                .iter()
                .min_by_key(|(_, until)| **until)
                .map(|(m, _)| m.clone())
        {
            state.models.remove(&oldest);
        }
        state
            .models
            .insert(model.clone(), now + Duration::from_secs(600));
    }
    if let Some((reason, seconds)) = stop {
        let until = now + Duration::from_secs(seconds);
        if state.stopped.as_ref().is_none_or(|s| s.until < until) {
            state.stopped = Some(Stop {
                reason,
                until,
                probe: None,
            });
        }
    }
    if state.stopped.is_none() && state.models.is_empty() && state.consecutive == 0 {
        inner.runtime.isolation.remove(&id);
    }
    if denied || stop.is_some() {
        super::runtime::wake_affected(inner, id);
    }
}

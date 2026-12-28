//! Account-local recovery for native and direct upstream rate limits.
use super::{AccountPolicy, Inner, Operations, Settings, runtime};
use crate::provider::Provider;
use std::time::Duration;
use tokio::time::Instant;
use uuid::Uuid;

pub(super) struct Cooldown {
    generation: String,
    // Width to use after a successful probe. The configured ceiling is never changed.
    limit: u32,
    phase: Phase,
}

enum Phase {
    Cooling {
        until: Instant,
        failures: u32,
        probe: Option<Uuid>,
    },
    Ramping {
        successes: u32,
    },
}

impl Cooldown {
    pub(super) fn until(&self) -> Option<Instant> {
        match self.phase {
            Phase::Cooling { until, .. } => Some(until),
            Phase::Ramping { .. } => None,
        }
    }

    pub(super) fn failures(&self) -> u32 {
        match self.phase {
            Phase::Cooling { failures, .. } => failures,
            Phase::Ramping { .. } => 0,
        }
    }

    pub(super) fn recovery_limit(&self, configured: u32) -> Option<u32> {
        (matches!(self.phase, Phase::Ramping { .. }) && self.limit < configured)
            .then_some(self.limit)
    }
}

pub(super) fn current<'a>(inner: &'a Inner, account: &AccountPolicy) -> Option<&'a Cooldown> {
    let state = inner.runtime.rate_limits.get(&account.id)?;
    let provider = account.route.as_ref()?;
    (state.generation == runtime::fingerprint(provider)).then_some(state)
}

// A removed route must not regain stale recovery state if the same credentials return.
pub(super) fn invalidate(inner: &mut Inner, next: &Settings) {
    inner.runtime.rate_limits.retain(|id, state| {
        next.accounts.iter().any(|a| {
            a.id == *id
                && a.route
                    .as_ref()
                    .is_some_and(|p| runtime::fingerprint(p) == state.generation)
        })
    });
}

pub(super) fn available(inner: &Inner, account: &AccountPolicy) -> bool {
    current(inner, account).is_none_or(|state| {
        let limit = match state.phase {
            Phase::Cooling { until, probe, .. } => {
                if until > Instant::now() || probe.is_some() {
                    return false;
                }
                1
            }
            Phase::Ramping { .. } => state.limit.min(account.max_concurrency),
        };
        Operations::active_count(inner, Some(account.id), None) < limit as usize
    })
}

// Called after availability and journal success under the same admission lock.
pub(super) fn claim(inner: &mut Inner, account: Option<Uuid>, request: Uuid) {
    if let Some(state) = account.and_then(|id| inner.runtime.rate_limits.get_mut(&id))
        && let Phase::Cooling { probe, .. } = &mut state.phase
    {
        *probe = Some(request);
    }
}

pub(super) fn finished(
    inner: &mut Inner,
    account: Uuid,
    provider: &Provider,
    lease: &super::Lease,
    success: bool,
    code: Option<&str>,
) {
    let request = lease.id;
    let policy = inner
        .settings
        .accounts
        .iter()
        .find(|a| a.id == account)
        .expect("validated route");
    let configured = policy.max_concurrency;
    if code == Some("UPSTREAM_RATE_LIMITED") {
        let now = Instant::now();
        let previous = current(inner, policy);
        // Multiple in-flight 429s extend one window, without repeatedly halving capacity.
        let same_window = previous
            .and_then(Cooldown::until)
            .is_some_and(|until| until > now);
        let mut failures = previous.map_or(0, Cooldown::failures);
        let mut limit = previous.map_or(configured, |s| s.limit.min(configured));
        if !same_window {
            failures = failures.saturating_add(1);
            limit = (limit / 2).max(1);
        }
        let fallback = (30u64 << failures.saturating_sub(1).min(4)).min(300);
        let until = lease
            .retry_after
            .map(|advice| advice.deadline().min(now + Duration::from_secs(3600)))
            .unwrap_or_else(|| now + Duration::from_secs(fallback))
            .max(previous.and_then(Cooldown::until).unwrap_or(now));
        inner.runtime.rate_limits.insert(
            account,
            Cooldown {
                generation: runtime::fingerprint(provider),
                limit,
                phase: Phase::Cooling {
                    until,
                    failures,
                    probe: None,
                },
            },
        );
        super::runtime::wake_affected(inner, account);
        return;
    }
    let Some(state) = inner.runtime.rate_limits.get_mut(&account) else {
        return;
    };
    match &mut state.phase {
        Phase::Cooling { probe, .. } => {
            if *probe != Some(request) {
                return;
            }
            if !success {
                *probe = None;
                return;
            }
            state.phase = Phase::Ramping { successes: 0 };
        }
        Phase::Ramping { successes } => {
            if !success {
                return;
            }
            // Add one slot per successful window of work, not per completion.
            *successes += 1;
            if *successes >= state.limit {
                state.limit += 1;
                *successes = 0;
            }
        }
    }
    if state.limit >= configured {
        inner.runtime.rate_limits.remove(&account);
    }
}

#[cfg(test)]
mod tests;

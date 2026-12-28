//! SIWC authorizes the public API, not ChatGPT's private wham/usage endpoint.
//! Only record explicit, typed window/credit evidence, never RPM or token totals.
use super::*;
use crate::operations::{
    Operations,
    quota::{QuotaReading, normalize_reading},
};
use reqwest::header::HeaderMap;

fn reading(headers: &HeaderMap) -> Option<QuotaReading> {
    let get = |name: &str| headers.get(name)?.to_str().ok().map(str::trim);
    let mut main = json!({});
    for window in ["primary", "secondary"] {
        let prefix = format!("x-codex-{window}");
        let number = |key: &str| {
            get(&format!("{prefix}-{key}"))?
                .parse::<u64>()
                .ok()
                .filter(|v| *v > 0)
        };
        if let Some(used) = get(&format!("{prefix}-used-percent"))
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|p| (0.0..=100.0).contains(p))
        {
            main[window] = json!({"usedPercent":used, "windowDurationMins":number("window-minutes"), "resetsAt":number("reset-at")});
        }
    }
    if let (Some(has), Some(unlimited)) = (
        get("x-codex-credits-has-credits").and_then(|s| s.parse::<bool>().ok()),
        get("x-codex-credits-unlimited").and_then(|s| s.parse::<bool>().ok()),
    ) {
        main["credits"] = json!({"hasCredits":has,"unlimited":unlimited,"balance":get("x-codex-credits-balance")});
    }
    if main.as_object()?.is_empty() {
        return None;
    }
    normalize_reading(&json!({"rateLimits":main}), false).ok()
}

pub(in crate::profiles) fn observe_notification(
    ops: &Operations,
    id: Uuid,
    provider: &Provider,
    raw: &Value,
) {
    if !provider.is_siwc() {
        return;
    }
    let Ok(mut reading) = normalize_reading(raw, false) else {
        return;
    };
    reading.windows.retain(|w| {
        w.bucket == "codex" && w.used_percent.is_some_and(|n| (0.0..=100.0).contains(&n))
    });
    reading.credits = reading
        .credits
        .filter(|c| c.balance.is_some() || c.has_credits.is_some() || c.unlimited);
    if reading.windows.is_empty() && reading.credits.is_none() {
        return;
    }
    // A per-app limit is not proof that the entire subscription is exhausted.
    for window in &mut reading.windows {
        window.reached = false;
        window.resets_at = window.resets_at.filter(|t| *t > 0);
        window.duration_mins = window.duration_mins.filter(|mins| *mins > 0);
    }
    reading.reset_credits = None;
    reading.plan_type = None;
    let _ = ops.publish_quota_reading(id, provider, provider.auth.clone(), Ok(reading));
}

pub(in crate::profiles) fn observe(
    ops: &Operations,
    id: Uuid,
    provider: &Provider,
    headers: &HeaderMap,
) {
    if provider.is_siwc()
        && let Some(value) = reading(headers)
    {
        // Failure to record incidental evidence must not cause a model replay.
        let _ = ops.publish_quota_reading(id, provider, provider.auth.clone(), Ok(value));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn siwc_quota_errors_only_use_structured_codes() {
        let limit = "subscription_sharing_usage_limit_exceeded";
        let unavailable = "subscription_sharing_usage_unavailable";
        assert!(usage_error(&json!({"error":{"message":limit}})).is_none());
        assert_eq!(
            usage_error(&json!({"response":{"error":{"code":limit}}}))
                .unwrap()
                .code,
            "UPSTREAM_RATE_LIMITED"
        );
        assert_eq!(
            usage_error(&json!({"error":{"code":unavailable}}))
                .unwrap()
                .code,
            "UPSTREAM_UNAVAILABLE"
        );
        let mut e = crate::upstream::status_error(reqwest::StatusCode::TOO_MANY_REQUESTS);
        e.retry_after =
            codex_http_client::RetryAfter::from_delay(std::time::Duration::from_secs(45));
        assert_eq!(request_error(e).retry_seconds(), Some(45));
    }
    #[test]
    fn siwc_quota_does_not_infer_plan_from_throttling_or_invalid_numbers() {
        let mut headers = HeaderMap::new();
        headers.insert("x-ratelimit-remaining-tokens", "0".parse().unwrap());
        headers.insert("x-codex-primary-used-percent", "NaN".parse().unwrap());
        assert!(reading(&headers).is_none());
        headers.insert("x-codex-primary-used-percent", "12.5".parse().unwrap());
        headers.insert("x-codex-primary-window-minutes", "300".parse().unwrap());
        headers.insert("x-codex-primary-reset-at", "2000000000".parse().unwrap());
        headers.insert("x-codex-credits-has-credits", "true".parse().unwrap());
        headers.insert("x-codex-credits-unlimited", "false".parse().unwrap());
        headers.insert("x-codex-credits-balance", "4.5".parse().unwrap());
        let value = reading(&headers).unwrap();
        assert_eq!(value.windows[0].used_percent, Some(12.5));
        assert_eq!(value.windows[0].duration_mins, Some(300));
        assert_eq!(value.windows[0].resets_at, Some(2_000_000_000_000));
        assert_eq!(value.credits.unwrap().balance.as_deref(), Some("4.5"));
        assert!(value.reset_credits.is_none());
    }
}

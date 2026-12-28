//! Normalize the fixed /wham/usage response through the common quota policy.
use super::*;
use crate::operations::quota::{self, QuotaReading, ResetRequest};
fn window(w: &Value) -> Value {
    if !w.is_object() {
        return Value::Null;
    }
    json!({"usedPercent":w["used_percent"],"windowDurationMins":w["limit_window_seconds"].as_u64().map(|v|v.div_ceil(60)),"resetsAt":w["reset_at"]})
}
fn bucket(value: &Value) -> Value {
    json!({"primary":window(&value["primary_window"]), "secondary":window(&value["secondary_window"])})
}
fn reading(raw: &Value, expected: &str) -> Result<QuotaReading> {
    if raw["account_id"].as_str().is_some_and(|v| v != expected) {
        return Err(changed());
    }
    let mut main = bucket(&raw["rate_limit"]);
    main["spendControlReached"] = raw["spend_control"]["reached"].clone();
    main["planType"] = raw["plan_type"].clone();
    main["rateLimitReachedType"] = raw["rate_limit_reached_type"]["type"]
        .as_str()
        .or_else(|| raw["rate_limit_reached_type"].as_str())
        .map(|s| json!(s))
        .unwrap_or_else(|| {
            if raw["rate_limit"]["limit_reached"] == true || raw["rate_limit"]["allowed"] == false {
                json!("rate_limit_reached")
            } else {
                Value::Null
            }
        });
    if let Some(credits) = raw.get("credits").filter(|c| c.is_object()) {
        main["credits"] = json!({"hasCredits":credits["has_credits"],"unlimited":credits["unlimited"],"balance":credits["balance"]});
    }
    let mut buckets = json!({"codex":main});
    for extra in raw["additional_rate_limits"]
        .as_array()
        .into_iter()
        .flatten()
        .take(31)
    {
        if let Some(name) = extra["metered_feature"]
            .as_str()
            .or_else(|| extra["limit_name"].as_str())
            .filter(|s| !s.is_empty() && s.len() <= 128 && *s != "codex")
        {
            buckets[name] = bucket(&extra["rate_limit"]);
        }
    }
    let reset = &raw["rate_limit_reset_credits"];
    let credits=reset["credits"].as_array().map(|list| list.iter().take(128).map(|c| {
        let expires=c["expires_at"].as_str().and_then(|s|chrono::DateTime::parse_from_rfc3339(s).ok()).map(|d|d.timestamp());
        json!({"id":c["id"],"status":c["status"],"resetType":c["reset_type"],"expiresAt":expires})
    }).collect::<Vec<_>>());
    let reading = quota::normalize_reading(
        &json!({"rateLimitsByLimitId":buckets,"rateLimitResetCredits":{"availableCount":reset["available_count"],"credits":credits}}),
        true,
    )?;
    if !raw["rate_limit"].is_object()
        && !raw["credits"].is_object()
        && !reset.is_object()
        && !reading.windows.iter().any(|w| w.reached)
    {
        return Err(Error::new(
            "QUOTA_UNSUPPORTED",
            "未获取到可识别的额度数据。",
        ));
    }
    Ok(reading)
}
fn unknown_reset() -> Error {
    Error::new("RESET_UNCERTAIN", "无法确认重置结果，请使用原请求核验。")
}
// Same wire fields as backend-client's private ConsumeRateLimitResetCreditRequest.
// Do not send the local quota context or generate another redemption ID.
#[derive(serde::Serialize)]
struct ConsumeCredit<'a> {
    redeem_request_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    credit_id: Option<&'a str>,
}

impl Account {
    async fn reset(&self, r: &ResetRequest) -> Result<String> {
        let body = ConsumeCredit {
            redeem_request_id: r.idempotency_key,
            credit_id: r.credit_id.as_deref(),
        };
        let response = self
            .request(Method::POST, "wham/rate-limit-reset-credits/consume")
            .json(&body)
            .send()
            .await
            .map_err(|_| unknown_reset())?;
        let raw = json_body(response, 128 * 1024)
            .await
            .map_err(|_| unknown_reset())?;
        Ok(match raw["code"].as_str() {
            Some("reset") => "reset",
            Some("already_redeemed") => "alreadyRedeemed",
            Some("nothing_to_reset") => "nothingToReset",
            Some("no_credit") => "noCredit",
            _ => return Err(unknown_reset()),
        }
        .into())
    }
    async fn usage(&self) -> Result<QuotaReading> {
        let response = self
            .request(Method::GET, "wham/usage")
            .send()
            .await
            .map_err(crate::upstream::http_error)?;
        let account = self
            .api
            .headers
            .get(codex_client::CHATGPT_ACCOUNT_ID_HEADER)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(changed)?;
        reading(&json_body(response, 1024 * 1024).await?, account)
    }
}
impl Profiles {
    pub(in crate::profiles) async fn official_quota(
        &self,
        id: Uuid,
        ops: &Operations,
        expected: &Provider,
        reset: Option<&ResetRequest>,
        settings: &Settings,
    ) -> Result<Option<(String, bool)>> {
        let a = Account::open(self, id, settings, Some(expected)).await?;
        let outcome = if let Some(r) = reset {
            r.validate()?;
            ops.require_reset_context(id, expected, &a.identity, &r.context)?;
            match a.reset(r).await {
                Ok(outcome) => Some(outcome),
                Err(e) => {
                    ops.quota_read_failed(id, expected, &e.code)?;
                    return Err(e);
                }
            }
        } else {
            None
        };
        let read = a.usage().await;
        let ok = read.is_ok();
        ops.publish_quota_reading(id, expected, a.identity, read)?;
        Ok(outcome.map(|value| (value, ok)))
    }
    pub(in crate::profiles) async fn official_subscription(
        &self,
        id: Uuid,
        ops: &Operations,
        expected: &Provider,
        manual: bool,
        settings: &Settings,
    ) -> Result<()> {
        let c = credential(self, id, Some(expected)).await?;
        let identity = oauth::fingerprint(&c.identity);
        let attempt = crate::now_ms();
        if !ops.subscription_attempt(id, expected, &identity, attempt, manual)? {
            return Ok(());
        }
        let result = async {
            let client = auth_client(self, id, settings).await?;
            #[cfg(not(test))]
            let base = ORIGIN.to_owned();
            #[cfg(test)]
            let base = tests::base_url();
            crate::profiles::subscription::fetch_subscription(
                &client,
                &base,
                c.access_token(),
                &c.identity.account_id,
            )
            .await
        }
        .await;
        if self
            .binding(id)
            .await?
            .is_none_or(|b| !route(&b, String::new()).same_route(expected))
        {
            return Err(changed());
        }
        ops.finish_subscription(id, expected, &identity, attempt, result)
    }
}

#[cfg(test)]
mod quota_tests {
    use super::*;

    #[test]
    fn workspace_reasons_match_native_and_direct_despite_remaining_credits() {
        use codex_protocol::protocol::RateLimitReachedType::*;
        for reason in [
            WorkspaceOwnerCreditsDepleted,
            WorkspaceMemberCreditsDepleted,
            WorkspaceOwnerUsageLimitReached,
            WorkspaceMemberUsageLimitReached,
        ] {
            let native = json!({"rateLimits":{"limitId":"codex","primary":{"usedPercent":8},
                "rateLimitReachedType":reason,"credits":{"hasCredits":true}}});
            assert!(quota::normalize(&native).unwrap()[0].reached, "{reason:?}");
            let mut direct = json!({"rate_limit_reached_type":{"type":reason},
                "credits":{"has_credits":true},"rate_limit":{"allowed":false,"limit_reached":true,"primary_window":{"used_percent":8}}});
            assert!(
                reading(&direct, "test").unwrap().windows[0].reached,
                "{reason:?}"
            );
            direct["rate_limit"] = Value::Null;
            direct["credits"] = Value::Null;
            assert!(reading(&direct, "test").unwrap().windows[0].reached);
            let other = json!({"rateLimitsByLimitId":{"other":native["rateLimits"]}});
            assert!(!quota::normalize(&other).unwrap()[0].reached);
        }
    }

    #[test]
    fn spend_control_is_account_bound_and_needs_explicit_evidence() {
        let mut raw = json!({"account_id":"test","spend_control":{"reached":true}});
        let result = reading(&raw, "test").unwrap();
        assert!(result.windows[0].reached);
        assert!(reading(&raw, "other").is_err());
        raw["rate_limit"] = json!({"primary_window":{"used_percent":8}});
        assert!(reading(&raw, "test").unwrap().windows[0].reached);
        for reached in [Value::Null, json!(false), json!("true")] {
            raw["spend_control"]["reached"] = reached;
            assert!(!reading(&raw, "test").unwrap().windows[0].reached);
        }
        assert!(
            reading(
                &json!({"rate_limit_reached_type":{"type":"unknown"}}),
                "test"
            )
            .is_err()
        );
    }
}

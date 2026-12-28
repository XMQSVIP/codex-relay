//! Classify only structured provider fields. No URL, message or arbitrary header
//! from an upstream error crosses the native Responses boundary.
use super::status_error;
use crate::error::Error;
use axum::http::{HeaderMap, StatusCode, header};
use codex_http_client::RetryAfter;
use serde_json::Value;
use std::time::Duration;

// Keep the existing positive-delay policy on standalone/compaction endpoints,
// including the RFC 2822 numeric timezone accepted by earlier clients.
pub(crate) fn retry_after(headers: &HeaderMap) -> Option<RetryAfter> {
    let raw = headers.get(header::RETRY_AFTER)?.to_str().ok()?.trim();
    RetryAfter::from_header(raw)
        .or_else(|| {
            let at = chrono::DateTime::parse_from_rfc2822(raw).ok()?.timestamp();
            let secs = u64::try_from(at - chrono::Utc::now().timestamp()).ok()?;
            RetryAfter::from_delay(Duration::from_secs(secs))
        })
        .filter(|a| !a.remaining_delay().is_zero())
}

fn advice(headers: &Value) -> Option<RetryAfter> {
    let mut values = headers
        .as_object()?
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("retry-after"));
    let (_, value) = values.next()?;
    if values.next().is_some() {
        return None;
    }
    match value {
        Value::String(raw) => RetryAfter::from_header(raw),
        _ => RetryAfter::from_delay(Duration::from_secs(value.as_u64()?)),
    }
}

pub(crate) fn event_retry_after(body: &Value) -> Option<RetryAfter> {
    advice(&body["error"]["headers"])
        .or_else(|| advice(&body["response"]["error"]["headers"]))
        .or_else(|| advice(&body["headers"]))
        .or_else(|| advice(&body["response"]["headers"]))
}

fn event_status(body: &Value) -> Option<StatusCode> {
    let status = body["status"].as_u64();
    let alias = body["status_code"].as_u64();
    let n = u16::try_from(status.or(alias)?).ok()?;
    (400..=599)
        .contains(&n)
        .then(|| StatusCode::from_u16(n).ok())
        .flatten()
}

pub(crate) fn connection_error(body: &Value) -> Option<Error> {
    let code = body["error"]["code"]
        .as_str()
        .or_else(|| body["response"]["error"]["code"].as_str())
        .or_else(|| body["code"].as_str())?;
    match code {
        "websocket_connection_limit_reached" => Some(Error::new(
            "UPSTREAM_WS_EXPIRED",
            "上游 WebSocket 已到使用时限，请携带完整历史重新请求。中转站未重发请求。",
        )),
        "previous_response_not_found" => Some(Error::new(
            "UPSTREAM_PREVIOUS_RESPONSE_NOT_FOUND",
            "上游已找不到上一条响应，请携带完整历史重新请求。中转站未重发请求。",
        )),
        _ => None,
    }
}

// Keep only the meter scope across SSE chunks, never the upstream headers.
const ACTIVE: &str = "x-codex-active-limit";

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum QuotaScope {
    #[default]
    General,
    Named,
}

fn general(value: &str) -> bool {
    value.trim().eq_ignore_ascii_case("codex")
}

impl QuotaScope {
    pub(crate) fn from_headers(headers: &HeaderMap) -> Self {
        if headers
            .get_all(ACTIVE)
            .iter()
            .any(|v| !v.to_str().is_ok_and(general))
        {
            Self::Named
        } else {
            Self::General
        }
    }
}

fn scoped_limit(body: &Value, detail: &Value) -> bool {
    if ["limit_id", "metered_limit_name"]
        .iter()
        .any(|key| detail[*key].as_str().is_some_and(|id| !general(id)))
    {
        return true;
    }
    [
        &body["headers"],
        &detail["headers"],
        &body["response"]["headers"],
    ]
    .into_iter()
    .filter_map(Value::as_object)
    .any(|fields| {
        fields
            .iter()
            .any(|(key, v)| key.eq_ignore_ascii_case(ACTIVE) && !v.as_str().is_some_and(general))
    })
}

pub(crate) fn response_error(status: StatusCode, body: &Value) -> Error {
    QuotaScope::General.response_error(status, body)
}

impl QuotaScope {
    pub(crate) fn response_error(self, status: StatusCode, body: &Value) -> Error {
        let status = if status.is_success() {
            if body["status"].is_number()
                && body["status_code"].is_number()
                && body["status"] != body["status_code"]
            {
                return Error::new("UPSTREAM_INVALID_RESPONSE", "上游返回的错误状态不一致。");
            }
            event_status(body).unwrap_or(status)
        } else {
            status
        };
        // Connection-scoped failures can also be wrapped in a 429. A single
        // invalid cursor must never cool down all requests on this account.
        if (status.is_success() || matches!(status.as_u16(), 400 | 404 | 409 | 429))
            && let Some(mut error) = connection_error(body)
        {
            error.retry_after = event_retry_after(body);
            return error;
        }
        let detail = if body["error"].is_object() {
            &body["error"]
        } else {
            &body["response"]["error"]
        };
        let code = detail["code"].as_str().or_else(|| body["code"].as_str());
        let http = status.as_u16();
        let quota_status = status.is_success() || matches!(http, 402 | 429);
        let spend_limit = matches!(
            code,
            Some(
                "api_key_spend_limit_exceeded"
                    | "project_spend_limit_exceeded"
                    | "organization_spend_limit_exceeded"
                    | "spend_limit_reached"
            )
        );
        let quota = matches!(
            code,
            Some(
                "insufficient_quota"
                    | "credit_balance_exhausted"
                    | "organization_usage_limit_exceeded"
            )
        ) || matches!(
            detail["type"].as_str(),
            Some("usage_limit_reached" | "insufficient_quota")
        );
        let mut error = match code {
            Some("context_length_exceeded")
                if status.is_success() || matches!(http, 400 | 413 | 422) =>
            {
                Error::new(
                    "UPSTREAM_CONTEXT_LENGTH_EXCEEDED",
                    "对话历史超过模型上下文窗口，请缩短输入或压缩历史。",
                )
            }
            Some("policy_capacity_unavailable")
                if status.is_success() || http == 429 || status.is_server_error() =>
            {
                Error::new(
                    "UPSTREAM_POLICY_CAPACITY",
                    "当前服务策略下暂时没有可用容量。",
                )
            }
            Some("server_is_overloaded")
                if status.is_success() || http == 429 || status.is_server_error() =>
            {
                Error::new("UPSTREAM_CAPACITY", "模型服务正忙，请稍后再试。")
            }
            _ if quota_status
                && (spend_limit
                    || quota && (self == Self::Named || scoped_limit(body, detail))) =>
            {
                Error::new(
                    "UPSTREAM_SCOPED_QUOTA_EXHAUSTED",
                    "上游报告专项额度或消费上限已用尽。",
                )
            }
            _ if quota_status && quota => Error::new(
                "UPSTREAM_QUOTA_EXHAUSTED",
                "上游额度已用尽，请检查账户可用额度。",
            ),
            _ if http == 429 => status_error(status),
            Some("account_deactivated" | "account_disabled" | "account_suspended") => {
                Error::new("UPSTREAM_ACCOUNT_DISABLED", "上游账户已停用。")
            }
            Some("model_not_found" | "model_not_allowed" | "model_access_denied") => {
                Error::new("UPSTREAM_MODEL_DENIED", "该账户无法使用请求的模型。")
            }
            Some("rate_limit_exceeded" | "rate_limit_error" | "slow_down")
                if status.is_success() =>
            {
                Error::new("UPSTREAM_RATE_LIMITED", "上游限流。")
            }
            Some("invalid_api_key" | "invalid_token") => {
                Error::new("UPSTREAM_AUTH_FAILED", "上游拒绝凭据。")
            }
            _ if !status.is_success() => status_error(status),
            _ => Error::new("UPSTREAM_REQUEST_FAILED", "上游请求失败。"),
        };
        if error.accepts_retry_after() {
            error.retry_after = event_retry_after(body);
        }
        error
    }
}

pub(crate) fn http_failure(
    status: StatusCode,
    body: Option<&[u8]>,
    headers: Option<&HeaderMap>,
    retry: Option<RetryAfter>,
) -> Error {
    // Treat large or malformed diagnostics as status-only errors.
    let mut error = body
        .filter(|b| b.len() <= 16 * 1024)
        .and_then(|b| serde_json::from_slice::<Value>(b).ok())
        .map(|value| {
            headers
                .map(QuotaScope::from_headers)
                .unwrap_or_default()
                .response_error(status, &value)
        })
        .unwrap_or_else(|| status_error(status));
    if error.accepts_retry_after() {
        error.retry_after = retry.or(error.retry_after);
    }
    error
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test(start_paused = true)]
    async fn wrapped_failures_use_only_authorized_fields_and_one_deadline() {
        let event = json!({"type":"error", "status_code":429, "headers":{"Retry-After":90},
            "error":{"message":"private","headers":{"rEtRy-AfTeR":"10","authorization":"private"}}});
        let error = response_error(StatusCode::OK, &event);
        assert_eq!(error.code, "UPSTREAM_RATE_LIMITED");
        assert_eq!(error.retry_seconds(), Some(10));
        tokio::time::advance(Duration::from_millis(4100)).await;
        let payload = crate::client_api::client_error(error.clone());
        assert_eq!(payload.headers()["retry-after"], "6");
        assert!(!payload.headers().contains_key("authorization"));
        assert!(!serde_json::to_string(&error).unwrap().contains("private"));
        tokio::time::advance(Duration::from_secs(6)).await;
        assert_eq!(error.retry_seconds(), Some(0));
        let fallback = json!({"status":429,"headers":{"retry-after":12},"error":{"headers":{"Retry-After":"invalid"}}});
        assert_eq!(
            response_error(StatusCode::OK, &fallback).retry_seconds(),
            Some(12)
        );
        let conflict = json!({"status":403,"status_code":429});
        assert_eq!(
            response_error(StatusCode::OK, &conflict).code,
            "UPSTREAM_INVALID_RESPONSE"
        );
        assert_eq!(
            response_error(StatusCode::UNAUTHORIZED, &event).code,
            "UPSTREAM_AUTH_FAILED"
        );
    }

    #[test]
    fn quota_errors_match_the_pinned_sdk_for_http_and_wrapped_ws() {
        use codex_protocol::protocol::CodexErrorInfo;
        let status = StatusCode::TOO_MANY_REQUESTS;
        for detail in [
            json!({"type":"usage_limit_reached","resets_at":1999999999}),
            json!({"type":"usage_limit_reached","code":"different_code"}),
            json!({"type":"insufficient_quota"}),
            json!({"code":"insufficient_quota"}),
            json!({"code":"credit_balance_exhausted"}),
            json!({"code":"organization_usage_limit_exceeded"}),
            json!({"code":"slow_down","type":"rate_limit_error"}),
            json!({"message":"usage_limit_reached"}),
        ] {
            let body = json!({"error":detail}).to_string();
            let sdk = codex_api::map_api_error(codex_api::ApiError::Transport(
                codex_api::TransportError::Http {
                    status,
                    body: Some(body.clone()),
                    retry_after: None,
                    headers: None,
                    url: None,
                },
            ))
            .to_codex_protocol_error();
            let expected = match sdk {
                CodexErrorInfo::UsageLimitExceeded => "UPSTREAM_QUOTA_EXHAUSTED",
                CodexErrorInfo::ResponseTooManyFailedAttempts { .. } => "UPSTREAM_RATE_LIMITED",
                other => panic!("unexpected SDK classification {other:?}"),
            };
            let event = json!({"type":"error","status_code":429,"error":detail});
            assert_eq!(
                http_failure(status, Some(body.as_bytes()), None, None).code,
                expected,
                "{detail}"
            );
            assert_eq!(
                response_error(StatusCode::OK, &event).code,
                expected,
                "{detail}"
            );
            assert_eq!(
                response_error(StatusCode::UNAUTHORIZED, &event).code,
                "UPSTREAM_AUTH_FAILED"
            );
        }
    }

    #[test]
    fn named_meters_and_spend_limits_never_block_the_whole_account() {
        let limited = "UPSTREAM_SCOPED_QUOTA_EXHAUSTED";
        for code in [
            "api_key_spend_limit_exceeded",
            "project_spend_limit_exceeded",
            "organization_spend_limit_exceeded",
            "spend_limit_reached",
        ] {
            let body = json!({"error":{"type":"insufficient_quota","code":code}});
            assert_eq!(
                response_error(StatusCode::TOO_MANY_REQUESTS, &body).code,
                limited
            );
        }
        for event in [
            json!({"type":"error","status":429,"headers":{"X-Codex-Active-Limit":"codex_other"},"error":{"type":"usage_limit_reached"}}),
            json!({"type":"response.failed","response":{"error":{"code":"insufficient_quota","headers":{"x-codex-active-limit":"codex_other"}}}}),
            json!({"type":"response.failed","response":{"error":{"type":"usage_limit_reached","limit_id":"codex_other"}}}),
        ] {
            let error = response_error(StatusCode::OK, &event);
            assert_eq!(error.code, limited);
            let (status, body) = crate::client_api::client_error_payload(&error);
            assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
            assert!(!body.to_string().contains("codex_other"));
        }
        let event = json!({"type":"response.failed","response":{"error":{"type":"usage_limit_reached","headers":{"x-codex-active-limit":"codex"}}}});
        assert_eq!(
            response_error(StatusCode::OK, &event).code,
            "UPSTREAM_QUOTA_EXHAUSTED"
        );
    }

    #[test]
    fn structured_errors_are_classified_without_using_raw_text() {
        for (code, internal, status, wire) in [
            (
                "context_length_exceeded",
                "UPSTREAM_CONTEXT_LENGTH_EXCEEDED",
                400,
                "context_length_exceeded",
            ),
            (
                "insufficient_quota",
                "UPSTREAM_QUOTA_EXHAUSTED",
                429,
                "insufficient_quota",
            ),
            (
                "credit_balance_exhausted",
                "UPSTREAM_QUOTA_EXHAUSTED",
                429,
                "insufficient_quota",
            ),
            (
                "slow_down",
                "UPSTREAM_RATE_LIMITED",
                429,
                "UPSTREAM_RATE_LIMITED",
            ),
            (
                "server_is_overloaded",
                "UPSTREAM_CAPACITY",
                503,
                "server_is_overloaded",
            ),
            (
                "policy_capacity_unavailable",
                "UPSTREAM_POLICY_CAPACITY",
                503,
                "policy_capacity_unavailable",
            ),
        ] {
            let failed = json!({"response":{"error":{"code":code,"message":"secret","headers":{"Retry-After":"45"}}}});
            let error = response_error(StatusCode::OK, &failed);
            assert_eq!(error.code, internal);
            let (actual, body) = crate::client_api::client_error_payload(&error);
            assert_eq!(actual.as_u16(), status);
            assert_eq!(body["error"]["code"], wire);
            assert!(!body.to_string().contains("secret"));
            assert_eq!(
                error.retry_seconds(),
                error.accepts_retry_after().then_some(45)
            );
        }
        let over = json!({"error":{"code":"server_is_overloaded"}});
        assert_eq!(
            response_error(StatusCode::TOO_MANY_REQUESTS, &over).code,
            "UPSTREAM_CAPACITY"
        );
        let huge = json!({"error":{"code":"context_length_exceeded","message":"x".repeat(16384)}})
            .to_string();
        for body in [
            huge.as_str(),
            "context_length_exceeded",
            r#"{"error":{"message":"context_length_exceeded"}}"#,
        ] {
            assert_eq!(
                http_failure(StatusCode::BAD_REQUEST, Some(body.as_bytes()), None, None).code,
                "UPSTREAM_REQUEST_REJECTED"
            );
        }
    }
}

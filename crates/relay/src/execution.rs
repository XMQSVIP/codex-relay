//! Shared ownership and diagnostics for native HTTP and WebSocket execution.
use crate::{
    error::{Error, Result},
    streaming::StreamSummary,
};
use std::{sync::OnceLock, time::Instant};
use uuid::Uuid;

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NativeExecution {
    pub thread: &'static str,
    pub reason: &'static str,
    pub auto_compaction: bool,
    // A start without a matching completion is not a reusable checkpoint.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub compaction_unfinished: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rebuild: Option<Rebuild>,
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Rebuild {
    pub history_items: usize,
    pub injected_items: usize,
    pub has_audio: bool,
    pub has_images: bool,
}

#[derive(Clone, Debug)]
pub struct RequestContext {
    pub id: Uuid,
    pub started: Instant,
    pub endpoint: Option<String>,
    pub websocket: bool,
    pub user_agent: Option<String>,
    pub subagent_kind: Option<String>,
    pub(crate) native_execution: OnceLock<NativeExecution>,
    pub(crate) original_model: Option<String>,
    pub(crate) identity_headers: crate::responses::affinity::identity::Headers,
    pub(crate) native_handoff: std::sync::Arc<crate::profiles::continuations::Handoff>,
    pub(crate) native_observation: std::sync::Arc<crate::profiles::continuations::Observation>,
    pub(crate) body_limit: Option<crate::responses::RequestLimit>,
    pub(crate) admission: Option<std::sync::Arc<Admission>>,
}
pub(crate) struct Admission {
    lease: std::sync::Mutex<Option<crate::operations::Lease>>,
    pub(crate) replay_origin: Option<crate::responses::ReplayOrigin>,
}
impl std::fmt::Debug for Admission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Admission")
    }
}
impl RequestContext {
    pub(crate) fn take_admission(&self) -> Option<crate::operations::Lease> {
        self.admission
            .as_ref()
            .and_then(|slot| slot.lease.lock().unwrap().take())
    }
    pub(crate) fn admit(
        &mut self,
        lease: crate::operations::Lease,
        replay_origin: Option<crate::responses::ReplayOrigin>,
    ) {
        self.admission = Some(std::sync::Arc::new(Admission {
            lease: std::sync::Mutex::new(Some(lease)),
            replay_origin,
        }));
    }
}
impl Default for RequestContext {
    fn default() -> Self {
        Self {
            id: Uuid::new_v4(),
            started: Instant::now(),
            endpoint: None,
            websocket: false,
            user_agent: None,
            subagent_kind: None,
            native_execution: OnceLock::new(),
            original_model: None,
            identity_headers: Default::default(),
            native_handoff: Default::default(),
            native_observation: Default::default(),
            body_limit: None,
            admission: None,
        }
    }
}

/// Local preparation ends at submission to app-server, before model output.
/// This is not a measurement of when encrypted upstream bytes leave the host.
pub(crate) struct PreflightTiming<'a> {
    pub native_execution: &'a OnceLock<NativeExecution>,
    id: Uuid,
    started: Instant,
    tracing: bool,
    last: Instant,
    stages: Vec<serde_json::Value>,
    pub cached_catalog: bool,
    pub reused_process: bool,
    pub native_process_id: Option<u32>,
    pub reused_thread: bool,
    pub injected_items: usize,
    pub preconnected: bool,
    pub native_reuse_reason: &'static str,
    pub native_identity_issue: Option<crate::responses::affinity::identity::IdentityIssue>,
    pub scoped_fork: bool,
}
impl<'a> PreflightTiming<'a> {
    pub fn new(context: &'a RequestContext) -> Self {
        Self {
            native_execution: &context.native_execution,
            id: context.id,
            started: context.started,
            tracing: crate::service_log::debug_enabled(),
            last: context.started,
            stages: Vec::new(),
            cached_catalog: false,
            reused_process: false,
            native_process_id: None,
            reused_thread: false,
            injected_items: 0,
            preconnected: false,
            native_reuse_reason: "not_evaluated",
            native_identity_issue: None,
            scoped_fork: false,
        }
    }
    pub fn mark(&mut self, stage: &'static str) {
        if !self.tracing {
            return;
        }
        let now = Instant::now();
        self.stages.push(
            serde_json::json!({"stage":stage,"ms":now.duration_since(self.last).as_millis()}),
        );
        self.last = now;
    }
    pub fn mark_history(&mut self, items: usize, batches: usize, rpc_time: std::time::Duration) {
        self.injected_items = items;
        if !self.tracing {
            return;
        }
        let now = Instant::now();
        self.stages.push(serde_json::json!({
            "stage":"history_injection","ms":now.duration_since(self.last).as_millis(),
            "items":items,"batches":batches,"rpcMs":rpc_time.as_millis()
        }));
        self.last = now;
    }
    pub fn submitted(&mut self, tool_results: bool) {
        if self.reused_thread {
            self.native_reuse_reason = if tool_results {
                "reused_tool"
            } else {
                "reused_thread"
            };
        }
        if !self.tracing || !crate::service_log::debug_enabled() {
            return;
        }
        let mut event = serde_json::json!({
            "event":"request_preflight","requestId":self.id,
            "measurementEnd":if tool_results { "native_tool_results_submit" } else { "native_turn_start_submit" },
            "totalMs":self.started.elapsed().as_millis(),
            "cachedNativeCatalog":self.cached_catalog,"reusedNativeProcess":self.reused_process,"nativeProcessId":self.native_process_id,
            "reusedNativeThread":self.reused_thread,"preconnectedNativeThread":self.preconnected,"stages":self.stages,
            "nativeReuseReason": self.native_reuse_reason
        });
        if let Some(issue) = self.native_identity_issue {
            event["nativeIdentityIssue"] = serde_json::json!(issue);
        }
        if self.scoped_fork {
            event["nativeIdentitySource"] = serde_json::json!("scoped_fork");
        }
        crate::service_log::debug(format_args!("{event}"));
    }
    pub fn acknowledged(&self) {
        if !self.tracing || !crate::service_log::debug_enabled() {
            return;
        }
        crate::service_log::debug(format_args!(
            "{}",
            serde_json::json!({
                "event":"native_turn_start_ack","requestId":self.id,
                "totalMs":self.started.elapsed().as_millis(),
                "afterSubmitMs":self.last.elapsed().as_millis()
            })
        ));
    }
}

/// The model result remains available even when process cleanup or storage fails.
pub struct ExecutionOutcome {
    pub model: Result<StreamSummary>,
    pub cleanup_error: Option<Error>,
}
impl ExecutionOutcome {
    pub fn failed(error: Error) -> Self {
        Self {
            model: Err(error),
            cleanup_error: None,
        }
    }
    pub fn error(&self) -> Option<Error> {
        self.model
            .as_ref()
            .err()
            .cloned()
            .or_else(|| {
                self.model
                    .as_ref()
                    .ok()
                    .filter(|s| s.outcome != "completed")
                    .map(|s| {
                        Error::new(
                            s.error_code.as_deref().unwrap_or("UPSTREAM_REQUEST_FAILED"),
                            s.error_message.as_deref().unwrap_or("原生请求未完成。"),
                        )
                    })
            })
            .or_else(|| self.cleanup_error.clone())
    }
}

pub fn cancelled(code: &str) -> bool {
    matches!(
        code,
        "REQUEST_CANCELLED"
            | "REQUEST_INTERRUPTED"
            | "STREAM_CANCELLED"
            | "STREAM_CONSUMER_CLOSED"
            | "SERVICE_SHUTDOWN"
    )
}

pub fn failure_stage(code: &str) -> &'static str {
    match code {
        "RESPONSE_STORAGE_FULL"
        | "RESPONSE_STORAGE"
        | "RESPONSE_CHAIN_MISMATCH"
        | "RESPONSE_ID_UNSUPPORTED" => "response_storage",
        "UPSTREAM_TRAILER_ERROR" => "upstream_stream",
        "OPERATIONS_STORAGE" => "statistics_storage",
        "STREAM_BACKPRESSURE" | "STREAM_CONSUMER_CLOSED" => "downstream",
        "REQUEST_CANCELLED" | "REQUEST_INTERRUPTED" | "STREAM_CANCELLED" | "SERVICE_SHUTDOWN" => {
            "cancellation"
        }
        _ => "native_execution",
    }
}

// app-server carries the entire provider error frame as JSON in TurnError.message
// for this 400. Match the complete envelope, never phrases from the description.
fn invalid_output_schema(value: &serde_json::Value) -> bool {
    let Some(raw) = value["message"].as_str().filter(|s| s.len() <= 16 * 1024) else {
        return false;
    };
    let Ok(frame) = serde_json::from_str::<serde_json::Value>(raw) else {
        return false;
    };
    let error = &frame["error"];
    frame["type"] == "error"
        && frame["status"] == 400
        && error["type"] == "invalid_request_error"
        && error["code"] == "invalid_json_schema"
        && error["param"] == "text.format.schema"
}

/// Classify structured native facts only; arbitrary message text is not a policy input.
pub fn native_failure(value: &serde_json::Value) -> Error {
    const AUTH_FAILED: &str = "中转站使用的账户未通过登录验证。请联系管理员检查登录状态。";
    const RATE_LIMITED: &str = "请求过于频繁，模型服务暂时限制了访问。请稍后再试。";
    // Native errors can carry the observed status inside a tagged enum variant.
    // Never infer a rate limit from arbitrary message text or unrelated fields.
    if let Some(status) = [
        "httpConnectionFailed",
        "responseStreamConnectionFailed",
        "responseStreamDisconnected",
        "responseTooManyFailedAttempts",
    ]
    .iter()
    .filter_map(|variant| value["codexErrorInfo"][variant]["httpStatusCode"].as_u64())
    .find(|code| matches!(code, 401 | 403 | 408 | 429 | 502..=504))
    {
        let mut error =
            crate::upstream::status_error(axum::http::StatusCode::from_u16(status as u16).unwrap());
        let reason = match status {
            401 => AUTH_FAILED,
            403 => "模型服务拒绝了访问。请联系管理员检查账户权限。",
            408 | 504 => "等待模型回复超时。请稍后再试。",
            429 => RATE_LIMITED,
            _ => "模型服务暂时不可用。请稍后再试。",
        };
        error.message = format!("{reason}（HTTP {status}）");
        return error;
    }
    let info = &value["codexErrorInfo"];
    let (code, message) = match info.as_str() {
        Some("rateLimitExceeded") => ("UPSTREAM_RATE_LIMITED", RATE_LIMITED),
        Some("usageLimitExceeded") => (
            "UPSTREAM_QUOTA_EXHAUSTED",
            "中转站当前使用的账户额度已用尽。请稍后再试，或联系管理员检查额度。",
        ),
        Some("sessionBudgetExceeded") => (
            "UPSTREAM_SESSION_BUDGET_EXHAUSTED",
            "当前会话的使用预算已用尽。请新建对话或调整会话预算。",
        ),
        Some("accountDeactivated" | "accountDisabled") => (
            "UPSTREAM_ACCOUNT_DISABLED",
            "中转站使用的账户已被停用。请联系管理员更换账户。",
        ),
        Some("modelNotFound") => (
            "UPSTREAM_MODEL_DENIED",
            "模型服务找不到所选模型。请检查模型名称或换一个模型。",
        ),
        Some("modelAccessDenied") => (
            "UPSTREAM_MODEL_DENIED",
            "当前账户无权使用所选模型。请切换模型或联系管理员。",
        ),
        Some("unauthorized") => ("UPSTREAM_AUTH_FAILED", AUTH_FAILED),
        Some("serverOverloaded" | "flexUnavailable") => (
            "UPSTREAM_CAPACITY",
            "模型服务正忙。请稍后再试，或切换模型。",
        ),
        Some("other" | "badRequest") if invalid_output_schema(value) => (
            "UPSTREAM_INVALID_JSON_SCHEMA",
            "模型服务拒绝了输出 JSON Schema（text.format.schema）。请检查严格模式下的必填字段和字段类型。",
        ),
        Some("badRequest") => (
            "UPSTREAM_REQUEST_REJECTED",
            "模型服务拒绝了这次请求。请检查输入内容、模型参数和工具设置。",
        ),
        Some("contextWindowExceeded") => (
            "UPSTREAM_CONTEXT_LENGTH_EXCEEDED",
            "对话内容超出了模型能处理的长度。请缩短输入、压缩历史或新建对话。",
        ),
        _ if info.get("responseStreamDisconnected").is_some() => (
            "UPSTREAM_REQUEST_FAILED",
            "模型服务在回复完成前断开了连接。请检查已收到的内容，再决定是否重试。",
        ),
        _ if info.get("httpConnectionFailed").is_some()
            || info.get("responseStreamConnectionFailed").is_some() =>
        {
            (
                "UPSTREAM_REQUEST_FAILED",
                "中转站无法连接模型服务。请稍后再试，若持续失败请联系管理员检查网络和代理。",
            )
        }
        _ if info.get("responseTooManyFailedAttempts").is_some() => (
            "UPSTREAM_REQUEST_FAILED",
            "多次尝试连接模型服务都未成功。请稍后再试，若持续失败请联系管理员。",
        ),
        _ => (
            "UPSTREAM_REQUEST_FAILED",
            "模型未能完成回复，具体原因未知。若问题持续，请把这条报错发给中转站管理员。",
        ),
    };
    Error::new(code, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn native_failures_explain_the_action_without_leaking_raw_messages() {
        for (info, code, hint) in [
            (
                json!("usageLimitExceeded"),
                "UPSTREAM_QUOTA_EXHAUSTED",
                "账户额度已用尽",
            ),
            (
                json!("sessionBudgetExceeded"),
                "UPSTREAM_SESSION_BUDGET_EXHAUSTED",
                "新建对话",
            ),
            (
                json!("contextWindowExceeded"),
                "UPSTREAM_CONTEXT_LENGTH_EXCEEDED",
                "缩短输入",
            ),
            (json!("badRequest"), "UPSTREAM_REQUEST_REJECTED", "模型参数"),
            (
                json!("rateLimitExceeded"),
                "UPSTREAM_RATE_LIMITED",
                "请求过于频繁",
            ),
            (json!("unauthorized"), "UPSTREAM_AUTH_FAILED", "登录状态"),
            (
                json!("accountDisabled"),
                "UPSTREAM_ACCOUNT_DISABLED",
                "更换账户",
            ),
            (
                json!("modelAccessDenied"),
                "UPSTREAM_MODEL_DENIED",
                "切换模型",
            ),
            (
                json!("modelNotFound"),
                "UPSTREAM_MODEL_DENIED",
                "检查模型名称",
            ),
            (
                json!("serverOverloaded"),
                "UPSTREAM_CAPACITY",
                "模型服务正忙",
            ),
            (
                json!({"responseStreamDisconnected":{"httpStatusCode":null}}),
                "UPSTREAM_REQUEST_FAILED",
                "断开了连接",
            ),
            (
                json!({"responseStreamConnectionFailed":{}}),
                "UPSTREAM_REQUEST_FAILED",
                "网络和代理",
            ),
            (
                json!({"other":{"httpStatusCode":429}}),
                "UPSTREAM_REQUEST_FAILED",
                "具体原因未知",
            ),
            (json!(null), "UPSTREAM_REQUEST_FAILED", "具体原因未知"),
        ] {
            let e = native_failure(
                &json!({"codexErrorInfo":info, "message":"usageLimitExceeded SECRET", "data":{"text":"SECRET"}}),
            );
            assert_eq!(e.code, code);
            assert!(e.message.contains(hint), "{}", e.message);
            assert!(!e.message.contains("SECRET"));
        }
    }

    #[test]
    fn native_http_failures_keep_status_and_give_a_readable_reason() {
        for (status, hint) in [
            (401, "登录"),
            (403, "权限"),
            (408, "超时"),
            (429, "频繁"),
            (502, "暂时不可用"),
            (503, "暂时不可用"),
            (504, "超时"),
        ] {
            let error = native_failure(
                &json!({"codexErrorInfo":{"responseStreamDisconnected":{"httpStatusCode":status}},"message":"SECRET"}),
            );
            assert!(error.message.contains(hint));
            assert!(error.message.contains(&format!("HTTP {status}")));
            assert!(!error.message.contains("SECRET"));
        }
    }
}

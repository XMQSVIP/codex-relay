//! Codex 桌面独立搜索协议。保留查询、引用与加密结果，不把搜索伪装成 Responses 推理。
use crate::{
    admin::AdminState,
    error::{Error, Result},
    execution::{ExecutionOutcome, RequestContext},
    inference::{CancelOnDrop, RequestJob},
    operations::{ClientAccess, Feature, RequestClass, RoutingRequest},
};
use axum::{
    body::{Bytes, to_bytes},
    extract::{Extension, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{sync::Arc, time::Duration};

pub(crate) const TIMEOUT: Duration = Duration::from_secs(300);

// Only a standalone string can be the native HTTP failure envelope. Array
// entries are search snippets, even if their text starts with an HTTP status.
fn native_http_failure(item: &Value) -> Option<(StatusCode, &str)> {
    let text = item["output"].as_str()?;
    let mut fields = text.split_ascii_whitespace();
    if !fields.next()?.eq_ignore_ascii_case("http") {
        return None;
    }
    let status = StatusCode::from_bytes(fields.next()?.trim_end_matches(':').as_bytes()).ok()?;
    (status.is_client_error() || status.is_server_error()).then_some((status, text))
}

fn explicit_failure(item: &Value) -> bool {
    item["success"] == false || !item["error"].is_null() || item["status"] == "failed"
}

pub(crate) fn native_output_failed(item: &Value) -> bool {
    explicit_failure(item) || native_http_failure(item).is_some()
}

// The app-server renders the HTTP body as Some("<escaped JSON>"). Only
// recognize known field names. Never forward messages, values or arbitrary paths.
fn rejected_search_param(text: &str) -> Option<&'static str> {
    const FIELDS: &[&str] = &[
        "model",
        "id",
        "commands",
        "input",
        "max_output_tokens",
        "reasoning",
        "settings",
        "settings.filters",
        "settings.filters.allowed_domains",
        "settings.filters.blocked_domains",
        "settings.search_context_size",
        "settings.external_web_access",
        "settings.allowed_callers",
        "settings.user_location",
        "settings.user_location.type",
        "settings.user_location.country",
        "settings.user_location.region",
        "settings.user_location.city",
        "settings.user_location.timezone",
        "settings.image_settings",
        "commands.search_query",
        "commands.image_query",
        "commands.literature_search_query",
        "commands.open",
        "commands.find",
        "commands.click",
        "commands.screenshot",
    ];
    if text.len() > 16 * 1024 {
        return None;
    }
    let body = text.split_once(':')?.1.trim();
    let unescaped;
    let body = if let Some(quoted) = body.strip_prefix("Some(").and_then(|s| s.strip_suffix(')')) {
        unescaped = serde_json::from_str::<String>(quoted).ok()?;
        &unescaped
    } else {
        body
    };
    let value: Value = serde_json::from_str(body).ok()?;
    let param = value["error"]["param"].as_str()?;
    FIELDS.iter().copied().find(|&field| field == param)
}

pub(crate) fn native_output_error(item: &Value) -> Option<Error> {
    if let Some((status, text)) = native_http_failure(item) {
        let mut error = crate::upstream::status_error(status);
        if matches!(
            status,
            StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
        ) {
            let param = rejected_search_param(text);
            error.invalid_request = Some((status, param));
            if let Some(param) = param {
                error.message.push_str(&format!("请检查搜索参数 {param}。"));
            }
        }
        return Some(error);
    }
    explicit_failure(item)
        .then(|| Error::new("UPSTREAM_TOOL_FAILED", "官方搜索工具执行失败，未重发请求。"))
}

pub(crate) struct SearchRequest {
    pub model: String,
    pub binding: String,
    pub body: Bytes,
}
pub(crate) struct SearchResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
    pub value: Value,
}
impl SearchRequest {
    async fn decode(request: Request) -> Result<Value> {
        let ct = request
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if !ct
            .split(';')
            .next()
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("application/json"))
        {
            return Err(Error::new(
                "UNSUPPORTED_MEDIA_TYPE",
                "搜索请求须使用 application/json。",
            ));
        }
        let encoding = crate::http_media::content_encoding(request.headers())?.to_owned();
        let body = to_bytes(request.into_body(), crate::media::BODY_LIMIT)
            .await
            .map_err(|_| Error::new("PAYLOAD_TOO_LARGE", "搜索请求超过 32 MiB 或读取失败。"))?;
        crate::responses::decode_body(&body, &encoding)
    }
    fn parse(value: Value) -> Result<Self> {
        let id = value["id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 512 && !s.chars().any(char::is_control))
            .ok_or_else(|| Error::new("INVALID_INPUT", "请提供有效的搜索会话 id。"))?;
        let model = value["model"]
            .as_str()
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= 256
                    && s.bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._:/-".contains(&c))
            })
            .ok_or_else(|| Error::new("INVALID_INPUT", "请提供有效的搜索 model。"))?
            .to_owned();
        if !value["commands"].is_object()
            && !value["input"].is_string()
            && !value["input"].is_array()
        {
            return Err(Error::new(
                "INVALID_INPUT",
                "搜索请求缺少 commands 对象或 input 上下文。",
            ));
        }
        if value
            .get("stream")
            .is_some_and(|v| !v.is_null() && *v != false)
        {
            return Err(Error::new(
                "INVALID_INPUT",
                "独立搜索仅支持完整 JSON 响应。",
            ));
        }
        // 只保存会话标识的摘要；规范化 JSON 确保准入校验与实际转发采用相同字段值。
        Ok(Self {
            model,
            binding: hex::encode(Sha256::digest(id.as_bytes())),
            body: serde_json::to_vec(&value)?.into(),
        })
    }
}
impl SearchResponse {
    fn error(&self) -> Option<Error> {
        (!self.status.is_success() || !self.value["error"].is_null()).then(|| {
            crate::upstream::QuotaScope::from_headers(&self.headers)
                .response_error(self.status, &self.value)
        })
    }
    fn response(self) -> Response {
        let mut response = (self.status, self.body).into_response();
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
        for name in [
            "retry-after",
            "x-request-id",
            "x-codex-relay-upstream-transport",
        ] {
            if let Some(value) = self.headers.get(name) {
                response.headers_mut().insert(
                    if name == "x-request-id" {
                        "x-upstream-request-id"
                    } else {
                        name
                    },
                    value.clone(),
                );
            }
        }
        response
    }
}
pub(crate) async fn read_response(
    mut response: reqwest::Response,
    api_key: bool,
) -> Result<SearchResponse> {
    let status = response.status();
    let headers = response.headers().clone();
    let limit = crate::images::RESPONSE_LIMIT;
    let too_large = || Error::new("PAYLOAD_TOO_LARGE", "搜索响应超过 64 MiB。");
    let data = if api_key {
        // API Key requests keep the provider's original transport.
        let mut data = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(crate::upstream::http_error)?
        {
            if data.len() + chunk.len() > limit {
                return Err(too_large());
            }
            data.extend_from_slice(&chunk);
        }
        data
    } else {
        crate::codex_http::read_limited(response, limit)
            .await
            .map_err(|error| {
                if error.code == "PAYLOAD_TOO_LARGE" {
                    too_large()
                } else {
                    error
                }
            })?
    };
    let value: Value = serde_json::from_slice(&data).unwrap_or_else(|_|json!({"error":{"code":"SEARCH_UPSTREAM_HTTP","message":format!("上游搜索返回 HTTP {}，响应不是 JSON。",status.as_u16())}}));
    // 不解析或重写 results / encrypted_output，未来字段与引用 ID 原样保留。
    Ok(SearchResponse {
        status,
        headers,
        body: serde_json::to_vec(&value)?.into(),
        value,
    })
}

pub(crate) async fn create(
    State(state): State<Arc<AdminState>>,
    Extension(access): Extension<ClientAccess>,
    Extension(mut context): Extension<RequestContext>,
    request: Request,
) -> Response {
    let request = match SearchRequest::decode(request).await.and_then(|mut value| {
        context.original_model = state.operations.apply_model_mapping(&access, &mut value)?;
        SearchRequest::parse(value)
    }) {
        Ok(request) => request,
        Err(error) => return reject(&state, &access, &context, None, error),
    };
    let pinned = match crate::upstream::search_account(
        &state.operations,
        &access,
        &request.binding,
        &request.model,
    ) {
        Ok(account) => account,
        Err(error) => return reject(&state, &access, &context, Some(&request.model), error),
    };
    let access = match pinned {
        Some((group, _)) => access.narrow(group),
        None => access,
    };
    let lease = match state
        .operations
        .acquire_sized(
            &access,
            RoutingRequest {
                id: context.id,
                endpoint: context.endpoint.clone(),
                client_transport: Some("http".into()),
                model: request.model.clone(),
                original_model: context.original_model.clone(),
                user_agent: context.user_agent.clone(),
                subagent_kind: context.subagent_kind.clone(),
                class: RequestClass::Search,
                features: vec![Feature::WebSearch],
                ..Default::default()
            },
            pinned.map(|(_, account)| account),
            request.body.len(),
        )
        .await
    {
        Ok(lease) => lease,
        Err(error) => return reject(&state, &access, &context, Some(&request.model), error),
    };
    let job = RequestJob {
        request_id: lease.request_id(),
        account: lease.account_id.expect("inference selects an account"),
        access: lease.dispatched_access(access),
        provider: lease
            .provider
            .clone()
            .expect("inference selects a provider"),
        model: request.model.clone(),
    };
    let cancel = state.shutdown.child_token();
    let guard = CancelOnDrop(cancel.clone());
    let registration = match state
        .profiles
        .register_inference(job.account, cancel.clone())
    {
        Ok(registration) => registration,
        Err(error) => {
            let _ = lease.complete::<()>(Err(error.clone()));
            return crate::client_api::client_error(error);
        }
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    state.tasks.clone().spawn(async move {
        let _registration = registration;
        let mut native_usage = None;
        let mut native_cleanup_confirmed = false;
        let result = async {
            state.check_route_loop(&job.provider.base_url).await?;
            // 账户和传输模式在发送前绑定。失败/超时不会切换账号或模式重放。
            state.profiles.search_request(&job, &state.operations, &request, cancel, &mut native_usage, &mut native_cleanup_confirmed).await
        }.await;
        let summary = result.as_ref().ok().map(|response| search_summary(&response.value));
        let result = result.and_then(|response| {
            if response.status.is_success()
                && (!response.value["output"].is_string() || !response.value["error"].is_null())
            {
                return Err(Error::new(
                    "UPSTREAM_INVALID_RESPONSE",
                    "上游搜索未返回有效的 output 结果。",
                ));
            }
            Ok(response)
        });
        let error = result.as_ref().err().cloned().or_else(|| result.as_ref().ok().and_then(SearchResponse::error));
        let outcome = match &error {
            Some(error) => failed_execution(
                error.clone(),
                native_usage.or_else(|| summary.and_then(|s| s.usage)),
                native_cleanup_confirmed,
            ),
            None => ExecutionOutcome { model: Ok(summary.expect("successful search has a response")), cleanup_error: None },
        };
        let mut lease = lease;
        lease.retry_after = result.as_ref().ok().and_then(|response|crate::upstream::retry_after(&response.headers));
        // Settlement reports storage faults through storageHealthy. The search
        // result is already known and repeating it could incur another charge.
        let _ = lease.finish_execution(&outcome, None);
        if error.is_some() {
            let (status, body) = match &result {
                Ok(response) => (response.status.as_u16(), response.value.clone()),
                Err(error) => { let (status, body) = crate::client_api::client_error_payload(error); (status.as_u16(), body) }
            };
            // 搜索输入可能携带完整对话；错误详情只保留模型和脱敏标记。
            let _ = state.operations.record_failure_content(context.id, Some(&json!({"body":{"model":job.model,"input":"[已省略搜索指令与上下文]"},"textOmitted":true})), &body, "http", Some(status));
        }
        let response = match result { Ok(response) => response.response(), Err(error) => crate::client_api::client_error(error) };
        let _ = state.operations.record_delivery(context.id, tx.send(response).is_ok());
    });
    let response = rx.await.unwrap_or_else(|_| {
        crate::client_api::client_error(Error::new(
            "UPSTREAM_REQUEST_FAILED",
            "搜索请求没有返回终态。",
        ))
    });
    drop(guard);
    response
}

fn search_summary(value: &Value) -> crate::streaming::StreamSummary {
    let mut summary = crate::upstream::summary(value, None);
    let usage = &value["usage"];
    // Only the top-level response describes this request. Never add tool results,
    // thread snapshots or native_usage to a second copy of the same counts.
    if usage.is_null() && value["native_usage"].is_object() {
        summary.usage = crate::streaming::Usage::parse(&value["native_usage"]).ok();
    } else if usage["total_tokens"].is_null()
        && let Some(input) = usage["input_tokens"].as_u64()
        && let Some(output) = usage["output_tokens"].as_u64()
        && let Some(total) = input.checked_add(output)
    {
        summary.usage = crate::streaming::Usage::parse(&json!({
            "inputTokens": input, "outputTokens": output, "totalTokens": total,
            "cachedInputTokens": usage["input_tokens_details"]["cached_tokens"],
            "cacheWriteInputTokens": usage["input_tokens_details"]["cache_write_tokens"],
            "reasoningOutputTokens": usage["output_tokens_details"]["reasoning_tokens"],
        }))
        .ok();
    }
    summary
}

fn failed_execution(
    error: Error,
    usage: Option<crate::streaming::Usage>,
    cleanup_confirmed: bool,
) -> ExecutionOutcome {
    let Some(usage) = usage else {
        return ExecutionOutcome::failed(error);
    };
    let mut summary = crate::upstream::summary(&Value::Null, None);
    summary.outcome = if crate::execution::cancelled(&error.code) {
        "cancelled"
    } else {
        "failed"
    }
    .into();
    summary.error_code = Some(error.code);
    summary.error_message = Some(error.message);
    summary.usage = Some(usage);
    summary.cleanup_confirmed = cleanup_confirmed;
    ExecutionOutcome {
        model: Ok(summary),
        cleanup_error: None,
    }
}

fn reject(
    state: &AdminState,
    access: &ClientAccess,
    context: &RequestContext,
    model: Option<&str>,
    error: Error,
) -> Response {
    let error = state
        .operations
        .record_client_rejection(context, access, "web.search", model, &error)
        .err()
        .unwrap_or(error);
    crate::client_api::client_error(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_search_rejection_preserves_status_and_only_known_parameters() {
        let body = json!({"error":{"param":"settings.filters.allowed_domains","message":"PRIVATE","code":"PRIVATE"}}).to_string();
        for output in [
            format!("http 400 Bad Request: Some({body:?})"),
            format!("HTTP 400: {body}"),
        ] {
            let error = native_output_error(&json!({"output":output})).unwrap();
            let (status, body) = crate::client_api::client_error_payload(&error);
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(body["error"]["code"], "UPSTREAM_REQUEST_REJECTED");
            assert_eq!(body["error"]["param"], "settings.filters.allowed_domains");
            assert_eq!(body["error"]["type"], "invalid_request_error");
            assert!(!body.to_string().contains("PRIVATE"));
        }
        for raw in [
            "PRIVATE".to_owned(),
            json!({"error":{"param":"commands.PRIVATE"}}).to_string(),
            "PRIVATE".repeat(4000),
        ] {
            let error =
                native_output_error(&json!({"output":format!("http 400 Bad Request: {raw}")}))
                    .unwrap();
            let (status, body) = crate::client_api::client_error_payload(&error);
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(body["error"]["param"].is_null());
            assert!(!body.to_string().contains("PRIVATE"));
        }
        assert!(
            native_output_error(&json!({"output":[{"type":"input_text","text":"HTTP 400"}]}))
                .is_none()
        );
        assert!(native_output_error(&json!({"output":"http 600"})).is_none());
        assert_eq!(
            native_output_error(&json!({"output":"http 429"}))
                .unwrap()
                .code,
            "UPSTREAM_RATE_LIMITED"
        );
        assert_eq!(
            native_output_error(&json!({"output":"PRIVATE","success":false}))
                .unwrap()
                .code,
            "UPSTREAM_TOOL_FAILED"
        );
    }

    #[tokio::test]
    async fn request_encoding_rejects_duplicate_and_non_ascii_headers() {
        for encodings in [
            vec![b"identity".as_slice(), b"gzip"],
            vec![b"\xff".as_slice()],
        ] {
            let mut request = Request::builder()
                .header(header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(
                    json!({"id":"s","model":"m","commands":{}}).to_string(),
                ))
                .unwrap();
            for encoding in encodings {
                request.headers_mut().append(
                    header::CONTENT_ENCODING,
                    axum::http::HeaderValue::from_bytes(encoding).unwrap(),
                );
            }
            assert!(
                matches!(SearchRequest::decode(request).await, Err(error) if error.code == "UNSUPPORTED_MEDIA_TYPE")
            );
        }
    }

    #[test]
    fn search_usage_counts_one_confirmed_source_and_rejects_incomplete_counts() {
        let native = json!({"inputTokens":8,"outputTokens":2,"totalTokens":10});
        let usage = json!({"input_tokens":8,"output_tokens":2,"total_tokens":10});
        for response in [
            json!({"native_usage":native}),
            json!({"usage":usage,"native_usage":native}),
        ] {
            assert_eq!(search_summary(&response).usage.unwrap().total_tokens, 10);
        }
        for response in [
            json!({"results":[{"usage":usage}]}),
            json!({"usage":{"total_tokens":10}}),
            json!({"usage":{"input_tokens":8}}),
            json!({"usage":{"input_tokens":8,"output_tokens":2,"total_tokens":9}}),
            json!({"usage":{"input_tokens":u64::MAX,"output_tokens":2}}),
        ] {
            assert!(search_summary(&response).usage.is_none());
        }
    }

    #[test]
    fn failed_search_settlement_preserves_usage_status_and_cleanup_without_guessing() {
        for (code, status) in [
            ("NATIVE_TOOL_PROTOCOL", "failed"),
            ("REQUEST_CANCELLED", "cancelled"),
        ] {
            for clean in [false, true] {
                let usage = crate::streaming::Usage::parse(
                    &json!({"inputTokens":20,"outputTokens":4,"totalTokens":24}),
                )
                .unwrap();
                let outcome =
                    failed_execution(Error::new(code, "fixture"), Some(usage.clone()), clean);
                assert_eq!(outcome.error().unwrap().code, code);
                let summary = outcome.model.unwrap();
                assert_eq!(summary.outcome, status);
                assert_eq!(summary.usage, Some(usage));
                assert_eq!(summary.cleanup_confirmed, clean);
            }
        }
        assert!(
            failed_execution(Error::new("NATIVE_TOOL_PROTOCOL", "fixture"), None, true)
                .model
                .is_err()
        );
    }
}

//! Explicit remote compaction. In-memory payloads; native auth or standalone SIWC.
mod host;
mod native;
mod plan;
mod rebuild;
pub(super) mod transport;

use super::Profiles;
use crate::{
    error::{Error, Result},
    execution::ExecutionOutcome,
    inference::RequestJob,
    operations::Operations,
    responses::Request,
    streaming::StreamSummary,
};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::borrow::Cow;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

// All values originate in the relay or the verified native worker. This
// identifies an upstream prefix only and never grants access to a thread.
pub(super) struct WireScope {
    pub(super) session: String,
    pub(super) thread: String,
    pub(super) number: u64,
    pub(super) context_window: Option<String>,
}

impl Profiles {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn compaction_request(
        &self,
        job: &RequestJob,
        ops: &Operations,
        request: &Request,
        history: &[Value],
        outgoing: mpsc::Sender<Value>,
        cancel: CancellationToken,
        context: Option<&crate::execution::RequestContext>,
    ) -> ExecutionOutcome {
        // Explicit compaction bypasses turn/start, so it has no live model/list
        // check. Require a current catalog for the same authorized route.
        let numeric_effort = request.reasoning["effort"]
            .as_str()
            .and_then(|id| id.parse::<u64>().ok());
        if let Some(n) = numeric_effort
            && !ops.transport_model_options(
                job.account,
                &job.provider,
                &job.model,
                false,
                Some(&n.to_string()),
            )
        {
            return ExecutionOutcome::failed(Error::new(
                "REASONING_EFFORT_UNAVAILABLE",
                "当前模型目录未确认该数字推理强度，请刷新账户模型目录或选择其他强度。",
            ));
        }
        let siwc = if job.provider.is_siwc() {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return ExecutionOutcome::failed(plan::cancelled()),
                result = self.plan_compaction_access(job, ops, request, history) => match result {
                    Ok(access) => Some(access),
                    Err(error) => return ExecutionOutcome::failed(error),
                }
            }
        } else {
            None
        };
        let location = if let Some(settings) = &self.proxy_settings {
            tokio::select! {
                _ = cancel.cancelled() => return ExecutionOutcome::failed(Error::new("REQUEST_CANCELLED", "压缩请求已取消。")),
                location = settings.resolve_location(job.account, false) => location,
            }
        } else {
            None
        };
        let official = if siwc.is_some() {
            None
        } else {
            match super::oauth::official::settings_for(self, job).await {
                Ok(settings) => settings,
                Err(error) => return ExecutionOutcome::failed(error),
            }
        };
        let mut resolved;
        let request = if official.is_some() {
            if !history.iter().all(super::oauth::official::valid_encryption) {
                return ExecutionOutcome::failed(Error::new(
                    "INVALID_INPUT",
                    "B 方案压缩历史的加密字段类型无效。",
                ));
            }
            match super::oauth::official::model_default(ops, job, request) {
                Ok(Some(level)) => {
                    resolved = request.clone();
                    let effort = level
                        .parse::<u64>()
                        .map(Value::from)
                        .unwrap_or_else(|_| Value::String(level.clone()));
                    resolved.reasoning["effort"] = Value::String(level);
                    if let Some(body) = &mut resolved.compaction_body {
                        body["reasoning"]["effort"] = effort;
                    }
                    &resolved
                }
                Ok(None) => request,
                Err(error) => return ExecutionOutcome::failed(error),
            }
        } else {
            request
        };
        let mut check = crate::responses::reuse::CompactionCheck::default();
        let (auth, hint) = if official.is_some()
            || (siwc.is_some() && self.official_settings(job.account).is_some())
        {
            (None, None)
        } else {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return ExecutionOutcome::failed(Error::new("REQUEST_CANCELLED", "压缩请求已取消。")),
                host = self.compaction_host(job, request, history, location.as_ref(), siwc.as_ref(), &mut check) => match host {
                    Ok(host) => host,
                    Err(error) => return ExecutionOutcome::failed(error),
                }
            }
        };
        let mut body = payload(request, history);
        if official.is_some() {
            super::oauth::official::repair_compaction(&mut body.options, history);
        }
        let projected = official.as_ref().and_then(|_| {
            super::oauth::official::project_compaction(request, history, &mut body.options)
        });
        // Only advertise Lite when the verified native layout was actually
        // produced. A matching cache key alone does not guarantee that.
        let mut lite = false;
        let mut aligned = None;
        let mut filtered_updates = 0;
        if let Some(matched) = &hint {
            if let Some(effort) = &matched.inherited_effort {
                body.options["reasoning"]["effort"] = json!(effort);
            }
            let projected_input = if siwc.is_none() {
                request
                    .compaction_projection(
                        history,
                        &mut body.options,
                        matched.use_responses_lite,
                        matched.injected_items(),
                        matched.injected_effort(),
                    )
                    .map(|mut projection| {
                        filtered_updates = projection.filtered_updates;
                        aligned = Some(matched.align_prefix(
                            history,
                            &mut projection.input,
                            projection.live_start,
                        ));
                        projection.input
                    })
            } else {
                request.matched_compaction_input(
                    history,
                    &mut body.options,
                    matched.use_responses_lite,
                    0,
                )
            };
            if let Some(input) = projected_input {
                body.input = input;
                lite = matched.use_responses_lite;
            }
        }
        if let Some(n) = numeric_effort {
            body.options["reasoning"]["effort"] = json!(n);
        }
        let has_time_item = location.is_some();
        if let Some(location) = location {
            align_location(&mut body, &location, chrono::Utc::now());
        }
        if let Some(access) = siwc {
            return self
                .plan_compaction(
                    job,
                    ops,
                    request,
                    body,
                    access,
                    hint.map(|h| h.thread),
                    outgoing,
                    cancel,
                )
                .await;
        }
        let mut observed = None;
        let observation = &mut observed;
        let cancellation = cancel.clone();
        let native_transport = official.is_none();
        let send = |client: reqwest::Client,
                    url: url::Url,
                    headers,
                    target: Option<super::oauth::official::CompactTarget>| async move {
            let connection = match &target {
                Some(target) if projected.is_some() && body.unchanged_input(history) => {
                    target.checkout(self, job, request, history, &body.options)?
                }
                _ => None,
            };
            let scope = target.map(|t| t.scope);
            let window = scope.as_ref().and_then(|s| s.context_window.clone());
            if projected.is_some_and(|layout| layout.inline()) {
                body.options.as_object_mut().unwrap().remove("tools");
            }
            if !native_transport {
                super::outbound::responses::filter_options(&mut body.options);
            }
            let headers = transport::prepare(
                job,
                request,
                &mut body.options,
                headers,
                scope.or_else(|| transport::native_scope(request, hint.as_ref().map(|h| h.thread))),
                lite,
                context.map(|c| &c.identity_headers),
            )?;
            // Commit to one transport before submission. Never retry a WS write
            // or an unknown result over HTTP. Both paths validate the same summary.
            let summary = if let Some(mut socket) = connection {
                let work = async {
                    socket
                        .submit(job, ops, request, body.options, &cancellation)
                        .await?;
                    let mut collector = Collector::default();
                    loop {
                        let item = socket.next().await?;
                        if let Some((event, sequence, sent)) = collector
                            .progress(item, Some(&outgoing), &cancellation, observation)
                            .await?
                        {
                            break send_terminal(event, sequence, sent, &outgoing, &cancellation)
                                .await;
                        }
                    }
                };
                tokio::time::timeout(std::time::Duration::from_secs(300), work)
                    .await
                    .map_err(|_| Error::new("UPSTREAM_TIMEOUT", "上游压缩超时，请求未重放。"))??
            } else {
                if !native_transport {
                    ops.record_direct_transport(
                        job.request_id,
                        "http",
                        "B 方案通过远程压缩接口执行显式压缩",
                    )?;
                }
                let post = client.post(url).headers(headers);
                let http = if let Some(layout) = projected {
                    post.json(&super::oauth::official::CompactBody {
                        layout,
                        options: &body.options,
                        input: &body.input,
                    })
                } else if !native_transport {
                    post.json(&body.filtered())
                } else if aligned.is_some() {
                    post.json(&native::Native(&body))
                } else {
                    post.json(&body)
                }
                .timeout(std::time::Duration::from_secs(300))
                .build()
                .map_err(crate::upstream::http_error)?;
                if native_transport && crate::service_log::enabled(crate::service_log::Level::Info)
                {
                    let key = body.options["prompt_cache_key"].as_str();
                    let key_source = match key {
                        None => "absent",
                        Some(id)
                            if hint
                                .as_ref()
                                .is_some_and(|h| uuid::Uuid::try_parse(id) == Ok(h.thread)) =>
                        {
                            "native_thread"
                        }
                        Some(_) => "isolated_session",
                    };
                    let (ids, resets) = aligned.unwrap_or_default();
                    let (_, details) = context
                        .map(|c| &c.identity_headers)
                        .unwrap_or(&Default::default())
                        .compaction_metadata(
                            request.compaction_body.as_ref().unwrap_or(&Value::Null),
                        );
                    crate::service_log::output(format_args!(
                        "{}",
                        json!({
                            "event":"compaction_preflight", "requestId":job.request_id,
                            "trigger":details["trigger"],"phase":details["phase"],
                            "cacheKeySource":key_source, "eligible":request.native_compaction_candidate(),
                            "matchedHistoryItems":hint.as_ref().map(|h| h.matched_items),
                            "initialInjectedItems":hint.as_ref().map(|h| h.injected_items()),
                            "filteredInjectedUpdates":filtered_updates,
                            "nativeLayout":aligned.is_some(), "responsesLite":lite,
                            "restoredItemIds":ids, "restoredCommandStates":resets,
                            "ledgerCheck":check,
                            "rpcComparison":hint.as_ref().filter(|_|aligned.is_some()).and_then(|h|{
                                let bytes = http.body()?.as_bytes()?;
                                h.compare_http(bytes, history, has_time_item)
                            }),
                            "wireItems":body.input.len()
                        })
                    ));
                }
                let response = client
                    .execute(http)
                    .await
                    .map_err(crate::upstream::http_error)?;
                read(
                    response,
                    &outgoing,
                    &cancellation,
                    observation,
                    job.request_id,
                )
                .await?
            };
            if let (Some(window), Some(digest)) = (window, summary)
                && !cancellation.is_cancelled()
                && job.revalidate(ops).is_ok()
            {
                super::oauth::official::remember_compaction(self, job, history, &window, digest);
            }
            Ok(())
        };
        let result = if let Some(settings) = official {
            super::oauth::official::dispatch(
                self,
                job,
                ops,
                settings,
                super::oauth::official::Endpoint::Compact(request),
                cancel,
                send,
            )
            .await
        } else {
            let send = |client, url, headers| send(client, url, headers, None);
            match auth {
                Some(auth) => {
                    self.authenticated_http(job, ops, "responses", auth, cancel, send)
                        .await
                }
                None => {
                    self.standalone_request(job, ops, "responses", cancel, send)
                        .await
                }
            }
        };
        finish(observed, result)
    }
}

fn finish(observed: Option<StreamSummary>, result: Result<()>) -> ExecutionOutcome {
    match (observed, result) {
        (Some(mut model), result) => {
            model.cleanup_confirmed = result.is_ok();
            ExecutionOutcome {
                model: Ok(model),
                cleanup_error: result.err(),
            }
        }
        (None, Err(error)) => ExecutionOutcome::failed(error),
        (None, Ok(())) => ExecutionOutcome::failed(invalid()),
    }
}

#[derive(serde::Serialize)]
struct Payload<'a> {
    #[serde(flatten)]
    options: Value,
    input: Vec<Cow<'a, Value>>,
}

impl Payload<'_> {
    // A standalone compaction can carry items outside the generation protocol.
    // Keep the full ledger and opaque data, but never fall back to caller metadata.
    fn filtered(&self) -> impl serde::Serialize + '_ {
        #[derive(serde::Serialize)]
        struct Filtered<'a> {
            #[serde(flatten)]
            options: &'a Value,
            input: Vec<super::outbound::responses::Envelope<'a>>,
        }
        Filtered {
            options: &self.options,
            input: self
                .input
                .iter()
                .map(|item| super::outbound::responses::Envelope::item(item))
                .collect(),
        }
    }

    // A trigger-only delta cannot represent a rewritten or newly inserted
    // input, e.g. an account-local time item. Compare borrows without rehashing.
    fn unchanged_input(&self, history: &[Value]) -> bool {
        self.input.len()==history.len() && self.input.iter().zip(history).all(|(item,original)| {
            matches!(item,Cow::Borrowed(value) if std::ptr::eq(*value,original))
        })
    }
}

fn payload<'a>(request: &Request, history: &'a [Value]) -> Payload<'a> {
    let mut body = request.compaction_body.clone().unwrap_or_else(|| json!({}));
    // Local identities/transport controls are not upstream parameters. Keep actual
    // model options (including tool schemas) instead of RPC compatibility rewrites.
    body.as_object_mut().unwrap().retain(|key, value| {
        // Keep explicit "" and [] but never add empty overrides.
        if matches!(key.as_str(), "instructions" | "tools") && value.is_null() {
            return false;
        }
        [
            "model",
            "instructions",
            "tools",
            "tool_choice",
            "parallel_tool_calls",
            "reasoning",
            "text",
            "include",
            "max_output_tokens",
            "access_programs",
        ]
        .contains(&key.as_str())
    });
    body["model"] = json!(request.model);
    // compaction_body was captured before the native fast -> priority mapping.
    // Use the validated tier, just like turn/start and cold prefix rebuilds.
    if let Some(tier) = &request.service_tier {
        body["service_tier"] = json!(tier);
    }
    let mut input: Vec<_> = history
        .iter()
        .filter(|v| request.omitted.keep(v))
        .map(Cow::Borrowed)
        .collect();
    if input
        .last()
        .is_none_or(|item| item["type"] != "compaction_trigger")
    {
        input.push(Cow::Owned(json!({"type":"compaction_trigger"})));
    }
    body["stream"] = json!(true);
    body["store"] = json!(false);
    Payload {
        options: body,
        input,
    }
}

// Explicit compaction bypasses thread/inject_items. Align only the wire copy
// and leave the terminal trigger last so existing history bindings stay valid.
fn align_location(
    body: &mut Payload<'_>,
    location: &crate::account_location::Location,
    now: chrono::DateTime<chrono::Utc>,
) {
    location.align_borrowed_items(&mut body.input, now);
    body.input.insert(
        body.input.len().saturating_sub(1),
        Cow::Owned(location.time_item(now)),
    );
    if let Some(tools) = body.options["tools"].as_array_mut() {
        location.align_search_tools(tools);
    }
}

fn invalid() -> Error {
    Error::new(
        "UPSTREAM_INVALID_RESPONSE",
        "上游未返回完整的远程压缩结果。",
    )
}

fn context_limit(value: &Value) -> Option<Error> {
    let code = value["error"]["code"]
        .as_str()
        .or_else(|| value["code"].as_str());
    (code == Some("context_length_exceeded")).then(|| {
        Error::new(
            "UPSTREAM_CONTEXT_LENGTH_EXCEEDED",
            "对话历史超过模型上下文窗口，无法压缩。请缩短历史或新建对话。",
        )
    })
}

fn upstream_failure(event: &Value, scope: crate::upstream::QuotaScope) -> Error {
    context_limit(&event["response"])
        .or_else(|| context_limit(event))
        .or_else(|| super::siwc::usage_error(event))
        .unwrap_or_else(|| scope.response_error(reqwest::StatusCode::OK, event))
}

// Only a structured code can confirm that the history was too long. Cap both
// the decoded error body and the time spent waiting for an optional diagnostic.
async fn rejection(response: reqwest::Response, request_id: uuid::Uuid) -> Error {
    let status = response.status();
    let mut error = crate::upstream::status_error(status);
    if matches!(status.as_u16(), 400 | 413 | 422 | 429) {
        let limit = (status == reqwest::StatusCode::TOO_MANY_REQUESTS).then(|| {
            (
                crate::upstream::QuotaScope::from_headers(response.headers()),
                crate::upstream::retry_after(response.headers()),
            )
        });
        let diagnostic = async {
            let mut stream = crate::upstream::native_http_chunks(response).ok()?;
            let mut bytes = Vec::new();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.ok()?;
                if bytes.len() + chunk.len() > 16 * 1024 {
                    return None;
                }
                bytes.extend_from_slice(&chunk);
            }
            serde_json::from_slice::<Value>(&bytes).ok()
        };
        let body = tokio::time::timeout(std::time::Duration::from_secs(1), diagnostic)
            .await
            .ok()
            .flatten()
            .unwrap_or(Value::Null);
        if let Some((scope, retry)) = limit {
            let mut failure = scope.response_error(status, &body);
            if failure.accepts_retry_after() {
                failure.retry_after = retry.or(failure.retry_after);
            }
            return failure;
        }
        let (code, param) = rejection_fields(&body);
        crate::service_log::event!(
            "{}",
            json!({
                "event":"compaction_rejected", "requestId":request_id,
                "httpStatus":status.as_u16(), "upstreamCode":code, "param":param
            })
        );
        if let Some(limit) = context_limit(&body) {
            return limit;
        }
        if let Some(code) = code {
            error.message.push_str(&format!(" 上游错误码 {code}。"));
        }
        if let Some(param) = param {
            error.message.push_str(&format!(" 涉及参数 {param}。"));
        }
    }
    error
}

// Neither free-form messages nor arbitrary codes/paths are safe to log. Even
// an apparently valid parameter name may contain user content or a tool name.
fn rejection_fields(body: &Value) -> (Option<&str>, Option<&str>) {
    let error = body.get("error").filter(|e| e.is_object()).unwrap_or(body);
    let code = error["code"].as_str().filter(|code| {
        matches!(
            *code,
            "context_length_exceeded"
                | "invalid_request_error"
                | "invalid_value"
                | "unsupported_value"
                | "invalid_type"
                | "unsupported_parameter"
                | "invalid_parameter"
                | "missing_required_parameter"
                | "unknown_parameter"
                | "invalid_json_schema"
                | "invalid_prompt"
                | "invalid_encrypted_content"
                | "invalid_service_tier"
                | "unsupported_service_tier"
                | "model_not_found"
                | "string_above_max_length"
                | "array_above_max_length"
                | "invalid_image"
        )
    });
    let param = error["param"].as_str().filter(|param| {
        matches!(
            *param,
            "service_tier"
                | "model"
                | "input"
                | "instructions"
                | "tools"
                | "tool_choice"
                | "parallel_tool_calls"
                | "reasoning"
                | "reasoning.effort"
                | "reasoning.summary"
                | "text"
                | "text.format"
                | "text.format.schema"
                | "include"
                | "max_output_tokens"
                | "prompt_cache_key"
                | "client_metadata"
                | "stream"
                | "store"
                | "access_programs"
        )
    });
    (code, param)
}

#[derive(Default)]
struct Collector {
    quota_scope: crate::upstream::QuotaScope,
    sequence: u64,
    items: Vec<Value>,
}
impl Collector {
    // HTTP/SSE and an existing WS share numbering, validation and accounting.
    // A terminal is returned to the caller before attempting downstream delivery.
    async fn progress(
        &mut self,
        mut event: Value,
        outgoing: Option<&mpsc::Sender<Value>>,
        cancel: &CancellationToken,
        observed: &mut Option<StreamSummary>,
    ) -> Result<Option<(Value, u64, bool)>> {
        if let Some(summary) = self.accept(&mut event)? {
            *observed = Some(summary);
            // A cold rebuild must not inject a summary different from the one announced by SSE.
            if outgoing.is_none()
                && event["type"] == "response.completed"
                && !self.items.is_empty()
                && event["response"]["output"].as_array() != Some(&self.items)
            {
                return Err(invalid());
            }
            let sent = self.items.iter().any(|item| item["type"] == "compaction");
            return Ok(Some((event, self.sequence, sent)));
        }
        event["sequence_number"] = json!(self.sequence);
        self.sequence += 1;
        if let Some(outgoing) = outgoing {
            send_event(event, outgoing, cancel).await?;
        }
        Ok(None)
    }
    fn accept(&mut self, event: &mut Value) -> Result<Option<StreamSummary>> {
        if !event.is_object() {
            return Err(invalid());
        }
        match event["type"].as_str() {
            Some("response.output_item.done") => {
                if self.items.len() >= 1024 {
                    return Err(invalid());
                }
                self.items.push(event["item"].clone());
            }
            Some("response.completed") => {
                let response = &mut event["response"];
                if !response.is_object() || !response["error"].is_null() {
                    return Err(invalid());
                }
                if response["output"].as_array().is_none_or(Vec::is_empty) {
                    response["output"] = json!(self.items);
                }
                let output = response["output"].as_array().ok_or_else(invalid)?;
                if !output.iter().any(|item| {
                    item["type"] == "compaction"
                        && item["encrypted_content"]
                            .as_str()
                            .is_some_and(|s| !s.is_empty())
                }) {
                    return Err(invalid());
                }
                if response["status"]
                    .as_str()
                    .is_some_and(|s| s != "completed")
                {
                    return Err(invalid());
                }
                // Output item values are never decoded, synthesized, or rewritten.
                return Ok(Some(crate::upstream::summary(response, None)));
            }
            Some("response.failed" | "response.incomplete" | "response.cancelled") => {
                let error = upstream_failure(event, self.quota_scope);
                let mut response = event["response"].take();
                let mut summary = crate::upstream::summary(&response, None);
                summary.outcome = "failed".into();
                summary.error_code = Some(error.code);
                summary.error_message = Some(error.message);
                summary.retry_after = error.retry_after;
                // Native/provider error text can echo history. Only our diagnostic
                // reaches the response or the failure journal.
                let fields = response.as_object_mut().ok_or_else(invalid)?;
                fields.retain(|k, _| {
                    matches!(
                        k.as_str(),
                        "id" | "object" | "created_at" | "model" | "usage"
                    )
                });
                response["output"] = json!([]);
                response["status"] = json!("failed");
                response["error"] =
                    json!({"code":summary.error_code,"message":summary.error_message});
                *event = json!({"type":"response.failed"});
                event["response"] = response;
                return Ok(Some(summary));
            }
            Some("error") => return Err(upstream_failure(event, self.quota_scope)),
            _ => {}
        }
        Ok(None)
    }
}

async fn read(
    response: reqwest::Response,
    outgoing: &mpsc::Sender<Value>,
    cancel: &CancellationToken,
    observed: &mut Option<StreamSummary>,
    request_id: uuid::Uuid,
) -> Result<Option<[u8; 32]>> {
    let (event, sequence, sent_item) =
        receive(response, Some(outgoing), cancel, observed, request_id).await?;
    send_terminal(event, sequence, sent_item, outgoing, cancel).await
}

// A rebuild consumes the validated HTTP result privately. Only client-initiated
// requests forward progress, terminal events and the issued summary to Codex.
async fn receive(
    response: reqwest::Response,
    outgoing: Option<&mpsc::Sender<Value>>,
    cancel: &CancellationToken,
    observed: &mut Option<StreamSummary>,
    request_id: uuid::Uuid,
) -> Result<(Value, u64, bool)> {
    if !response.status().is_success() {
        return Err(rejection(response, request_id).await);
    }
    let quota_scope = crate::upstream::QuotaScope::from_headers(response.headers());
    let mut stream = crate::upstream::native_http_chunks(response)?;
    // Remote compaction v2 streams Responses events, while standalone
    // compaction can return a JSON object. Decide once from the decoded body,
    // never from a missing or misleading Content-Type or by retrying a POST.
    let first = loop {
        let chunk = stream.next().await.ok_or_else(invalid)??;
        if !chunk.trim_ascii_start().is_empty() {
            break chunk;
        }
    };
    if first.trim_ascii_start().starts_with(b"{") {
        let mut document = first.to_vec();
        while let Some(chunk) = stream.next().await {
            document.extend_from_slice(&chunk?);
        }
        let response = serde_json::from_slice::<Value>(&document).map_err(|_| invalid())?;
        let (event, summary) = json_compaction_event(response, quota_scope)?;
        *observed = Some(summary);
        return Ok((event, 0, false));
    }
    let mut parser = crate::upstream::dispatch::Events::responses();
    let mut collector = Collector {
        quota_scope,
        ..Default::default()
    };
    let mut stream = futures_util::stream::iter([Ok(first)]).chain(stream);
    while let Some(chunk) = stream.next().await {
        for event in parser.push(&chunk?)? {
            // Match the socket reader: transport metadata, quota messages and
            // keepalives are not compaction output or progress.
            match event["type"].as_str() {
                Some("response.metadata") => continue,
                Some(kind) if kind == "error" || kind.starts_with("response.") => {}
                _ if !event["error"].is_null() => {
                    return Err(upstream_failure(&event, quota_scope));
                }
                _ => continue,
            }
            if let Some(end) = collector
                .progress(event, outgoing, cancel, observed)
                .await?
            {
                return Ok(end);
            }
        }
        if parser.ended() {
            break;
        }
    }
    Err(invalid())
}

fn json_compaction_event(
    response: Value,
    quota_scope: crate::upstream::QuotaScope,
) -> Result<(Value, StreamSummary)> {
    if !response.is_object() {
        return Err(invalid());
    }
    let failed = response["status"] == "failed" || !response["error"].is_null();
    let mut event = json!({"type": if failed {"response.failed"} else {"response.completed"}});
    event["response"] = response;
    // Some compatible upstreams return the standalone compaction object even
    // when the request asked for a streamed Responses result. Normalize only
    // the missing envelope status; the opaque output items remain untouched.
    if event["response"]["status"].is_null() {
        event["response"]["status"] = json!("completed");
    }
    let summary = Collector {
        quota_scope,
        ..Default::default()
    }
    .accept(&mut event)?
    .ok_or_else(invalid)?;
    Ok((event, summary))
}

async fn send_terminal(
    mut event: Value,
    mut sequence: u64,
    sent_item: bool,
    outgoing: &mpsc::Sender<Value>,
    cancel: &CancellationToken,
) -> Result<Option<[u8; 32]>> {
    // Codex installs the encrypted item from output_item.done, even when the
    // upstream returned it only in the completed response or a JSON document.
    if !sent_item
        && event["type"] == "response.completed"
        && let Some(output) = event["response"]["output"].as_array()
    {
        for (index, item) in output
            .iter()
            .enumerate()
            .filter(|(_, item)| item["type"] == "compaction")
        {
            let done = json!({"type":"response.output_item.done", "sequence_number":sequence,
                "output_index":index, "item":item});
            send_event(done, outgoing, cancel).await?;
            sequence += 1;
        }
    }
    event["sequence_number"] = sequence.into();
    let summary = if event["type"] == "response.completed" {
        event["response"]["output"]
            .as_array()
            .and_then(|items| super::oauth::official::summary_digest(items))
    } else {
        None
    };
    send_event(event, outgoing, cancel).await?;
    Ok(summary)
}

async fn send_event(
    event: Value,
    outgoing: &mpsc::Sender<Value>,
    cancel: &CancellationToken,
) -> Result<()> {
    tokio::select! {
        _ = cancel.cancelled() => return Err(Error::new("REQUEST_CANCELLED", "压缩请求已取消。")),
        result = tokio::time::timeout(std::time::Duration::from_secs(5), outgoing.send(event)) => {
            result.map_err(|_| Error::new("STREAM_BACKPRESSURE", "下游读取过慢。"))?
                .map_err(|_| Error::new("STREAM_CONSUMER_CLOSED", "下游已断开。"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_compaction_uses_the_validated_tier_and_a_single_trigger() {
        for (tier, expected) in [
            (None, None),
            (Some("fast"), Some("priority")),
            (Some("priority"), Some("priority")),
            (Some("default"), Some("default")),
            (Some("flex"), Some("flex")),
            (Some("auto"), Some("auto")),
            (Some("ultrafast"), Some("ultrafast")),
        ] {
            let mut input = json!({"model":"m", "input":[{"role":"user","content":"test"}],
                "client_metadata":{"x-codex-turn-metadata":json!({"request_kind":"compaction",
                    "compaction":{"trigger":"auto","phase":"mid_turn"}}).to_string()}});
            if let Some(tier) = tier {
                input["service_tier"] = json!(tier);
            }
            let request = Request::parse(input).unwrap();
            assert!(request.compact);
            let mut body = payload(&request, &request.input);
            assert_eq!(
                body.options
                    .get("service_tier")
                    .map(|v| v.as_str().unwrap()),
                expected
            );
            // Reconstructing a matched Responses Lite history must not restore the raw alias.
            body.input = request
                .matched_compaction_input(&request.input, &mut body.options, true, 0)
                .unwrap();
            let sent = serde_json::to_value(body).unwrap();
            assert_eq!(sent["service_tier"].as_str(), expected);
            assert_eq!(
                sent["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|v| v["type"] == "compaction_trigger")
                    .count(),
                1
            );
        }
    }

    #[tokio::test]
    async fn rejected_compaction_reports_only_known_codes_and_parameters() {
        for (body, expected_code, expected_param) in [
            (
                json!({"error":{"code":"unsupported_value","param":"service_tier","message":"PRIVATE"}}),
                Some("unsupported_value"),
                Some("service_tier"),
            ),
            (
                json!({"code":"invalid_value","param":"reasoning.effort","detail":"PRIVATE"}),
                Some("invalid_value"),
                Some("reasoning.effort"),
            ),
            (
                json!({"error":{"code":"PRIVATE","param":"tools.PRIVATE","message":"service_tier"}}),
                None,
                None,
            ),
            (
                json!({"error":{"code":null,"param":"service_tier","message":"PRIVATE"}}),
                None,
                Some("service_tier"),
            ),
        ] {
            assert_eq!(rejection_fields(&body), (expected_code, expected_param));
            let response = axum::http::Response::builder()
                .status(400)
                .header("content-encoding", "zstd")
                .body(reqwest::Body::from(
                    zstd::encode_all(body.to_string().as_bytes(), 1).unwrap(),
                ))
                .unwrap();
            let error = rejection(response.into(), uuid::Uuid::nil()).await;
            assert_eq!(error.code, "UPSTREAM_REQUEST_REJECTED");
            assert!(error.message.contains("HTTP 400"));
            assert!(!error.message.contains("PRIVATE"));
            for field in [expected_code, expected_param].into_iter().flatten() {
                assert!(error.message.contains(field));
            }
            if expected_param.is_none() {
                assert!(!error.message.contains("service_tier"));
            }
        }
    }

    #[tokio::test]
    async fn compressed_json_and_sse_keep_opaque_items_and_reject_invalid_encodings() {
        use std::io::Write;
        let response = json!({"status":"completed", "output":[{
            "type":"compaction","id":"cmp_a","encrypted_content":"opaque","extra":true
        }]});
        let sse = format!(
            "data: {}\n\n",
            json!({"type":"response.completed","response":response})
        );
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gzip.write_all(sse.as_bytes()).unwrap();
        let zstd = zstd::encode_all(response.to_string().as_bytes(), 1).unwrap();
        for (encoding, media_type, bytes, valid) in [
            ("gzip", "text/event-stream", gzip.finish().unwrap(), true),
            ("Zstd", "application/json", zstd.clone(), true),
            (
                "zstd",
                "application/json",
                zstd[..zstd.len() - 1].to_vec(),
                false,
            ),
            ("gzip", "text/event-stream", sse.as_bytes().to_vec(), false),
            (
                "zstd,gzip",
                "text/event-stream",
                sse.as_bytes().to_vec(),
                false,
            ),
            (
                "br",
                "application/json",
                response.to_string().into_bytes(),
                false,
            ),
        ] {
            let http = axum::http::Response::builder()
                .header("content-type", media_type)
                .header("content-encoding", encoding)
                .body(reqwest::Body::from(bytes))
                .unwrap();
            let (tx, mut rx) = mpsc::channel(2);
            let mut observed = None;
            let result = read(
                http.into(),
                &tx,
                &CancellationToken::new(),
                &mut observed,
                uuid::Uuid::nil(),
            )
            .await;
            if valid {
                result.unwrap();
                let done = rx.try_recv().unwrap();
                assert_eq!(done["type"], "response.output_item.done");
                assert_eq!(done["item"], response["output"][0]);
                assert_eq!(rx.try_recv().unwrap()["response"], response);
                assert!(observed.is_some());
            } else {
                assert_eq!(result.unwrap_err().code, "UPSTREAM_INVALID_RESPONSE");
                assert!(observed.is_none() && rx.try_recv().is_err());
            }
        }
    }

    #[tokio::test]
    async fn compaction_uses_the_decoded_body_even_with_missing_or_wrong_media_type() {
        let response = json!({
            "id":"cmp_response", "status":"completed",
            "output":[{"type":"compaction","encrypted_content":"opaque"}],
            "usage":{"input_tokens":4,"output_tokens":2,"total_tokens":6}
        });
        for (content_type, is_json) in [
            (Some("Application/JSON; charset=utf-8"), true),
            (Some("Text/Event-Stream"), false),
            (Some("TEXT/EVENT-STREAM ; charset=utf-8"), false),
            (Some("application/json"), false),
            (Some("text/plain"), false),
            (Some("text/event-stream"), true),
            (None, true),
            (None, false),
        ] {
            let body = if is_json {
                response.to_string()
            } else {
                let metadata = json!({"type":"response.metadata","headers":{"private":true}});
                format!(
                    "\u{feff}data: {{}}\r\rdata: {metadata}\r\rdata: {}\r\r",
                    json!({"type":"response.completed","response":response})
                )
            };
            let mut builder = axum::http::Response::builder();
            if let Some(content_type) = content_type {
                builder = builder.header("content-type", content_type);
            }
            // Split the SSE BOM across reads or deliver JSON whitespace separately.
            let prefix = if is_json { " \r\n" } else { "" };
            let chunks = format!("{prefix}{body}")
                .into_bytes()
                .into_iter()
                .map(|b| Ok::<_, std::io::Error>(vec![b]));
            let body = reqwest::Body::wrap_stream(futures_util::stream::iter(chunks));
            let http = reqwest::Response::from(builder.body(body).unwrap());
            let (tx, mut rx) = mpsc::channel(8);
            let mut observed = None;
            read(
                http,
                &tx,
                &CancellationToken::new(),
                &mut observed,
                uuid::Uuid::nil(),
            )
            .await
            .unwrap();
            let done = rx.try_recv().unwrap();
            assert_eq!(done["type"], "response.output_item.done");
            assert_eq!(done["item"], response["output"][0]);
            assert_eq!(done["sequence_number"], 0);
            assert_eq!(done["output_index"], 0);
            let event = rx.try_recv().unwrap();
            assert_eq!(event["type"], "response.completed");
            assert_eq!(event["response"], response, "{content_type:?}");
            assert_eq!(event["sequence_number"], 1);
            assert!(rx.try_recv().is_err());
            assert_eq!(observed.unwrap().usage.unwrap().total_tokens, 6);
        }
    }

    #[tokio::test]
    async fn context_limit_requires_an_explicit_bounded_error_code() {
        let body = json!({"error":{"code":"context_length_exceeded","message":"PRIVATE"}});
        for (status, document, expected) in [
            (400, body.clone(), "UPSTREAM_CONTEXT_LENGTH_EXCEEDED"),
            (
                400,
                json!({"error":{"message":"context_length_exceeded PRIVATE"}}),
                "UPSTREAM_REQUEST_REJECTED",
            ),
            (
                413,
                json!({"error":{"code":"context_length_exceeded","message":"x".repeat(16384)}}),
                "UPSTREAM_REQUEST_REJECTED",
            ),
            (429, body.clone(), "UPSTREAM_RATE_LIMITED"),
            (
                429,
                json!({"error":{"type":"usage_limit_reached"}}),
                "UPSTREAM_QUOTA_EXHAUSTED",
            ),
            (
                429,
                json!({"error":{"type":"usage_limit_reached","message":"x".repeat(16384)}}),
                "UPSTREAM_RATE_LIMITED",
            ),
        ] {
            let response = axum::http::Response::builder()
                .status(status)
                .body(reqwest::Body::from(document.to_string()))
                .unwrap();
            let error = rejection(response.into(), uuid::Uuid::nil()).await;
            assert_eq!(error.code, expected);
            assert!(!error.message.contains("PRIVATE"));
        }
        let mut event =
            json!({"type":"error","code":"context_length_exceeded","message":"PRIVATE"});
        let error = Collector::default().accept(&mut event).unwrap_err();
        assert_eq!(error.code, "UPSTREAM_CONTEXT_LENGTH_EXCEEDED");
        let (status, payload) = crate::client_api::client_error_payload(&error);
        assert_eq!(status, 400);
        assert_eq!(payload["error"]["code"], "context_length_exceeded");
        assert!(!payload.to_string().contains("PRIVATE"));
    }

    #[test]
    fn failed_compaction_redacts_history_and_preserves_usage() {
        let response = json!({"id":"r","status":"failed","output":[{"encrypted_content":"PRIVATE"}],
            "usage":{"input_tokens":4,"output_tokens":2,"total_tokens":6},
            "error":{"code":"context_length_exceeded","message":"PRIVATE"},"metadata":{"text":"PRIVATE"}});
        let mut event = json!({"type":"response.failed","response":response,"message":"PRIVATE"});
        let summary = Collector::default().accept(&mut event).unwrap().unwrap();
        let (json_event, json_summary) =
            json_compaction_event(response, Default::default()).unwrap();
        assert_eq!(event, json_event);
        assert_eq!(event["response"]["output"], json!([]));
        assert!(!event.to_string().contains("PRIVATE"));
        for observed in [summary, json_summary] {
            assert_eq!(observed.outcome, "failed");
            assert_eq!(
                observed.error_code.as_deref(),
                Some("UPSTREAM_CONTEXT_LENGTH_EXCEEDED")
            );
            assert_eq!(observed.usage.unwrap().total_tokens, 6);
        }
    }

    #[tokio::test]
    async fn compaction_backoff_only_trusts_valid_rate_limit_headers() {
        for (status, value, expected) in [
            (429, "7", Some(7)),
            (429, "0", None),
            (429, "invalid", None),
            (403, "7", None),
        ] {
            let http = reqwest::Response::from(
                axum::http::Response::builder()
                    .status(status)
                    .header("retry-after", value)
                    .body(reqwest::Body::from("private body"))
                    .unwrap(),
            );
            let (tx, mut rx) = mpsc::channel(8);
            let mut observed = None;
            let error = read(
                http,
                &tx,
                &CancellationToken::new(),
                &mut observed,
                uuid::Uuid::nil(),
            )
            .await
            .unwrap_err();
            assert_eq!(error.retry_seconds(), expected);
            assert!(!error.message.contains("private body"));
            assert!(observed.is_none() && rx.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn invalid_compaction_bodies_do_not_produce_a_summary() {
        for (content_type, body) in [
            ("text/event-streaming", "{}"),
            ("application/jsonp", "{}"),
            ("text/html", "<html>error</html>"),
            ("application/json", "data: [DONE]\n\n"),
            ("text/event-stream", "   "),
        ] {
            let http = reqwest::Response::from(
                axum::http::Response::builder()
                    .header("content-type", content_type)
                    .body(reqwest::Body::from(body))
                    .unwrap(),
            );
            let (tx, _) = mpsc::channel(8);
            let mut observed = None;
            assert_eq!(
                read(
                    http,
                    &tx,
                    &CancellationToken::new(),
                    &mut observed,
                    uuid::Uuid::nil()
                )
                .await
                .unwrap_err()
                .code,
                "UPSTREAM_INVALID_RESPONSE",
                "{content_type}"
            );
            assert!(observed.is_none());
        }
    }

    #[test]
    fn real_items_are_preserved_and_usage_unknown_stays_unknown() {
        let item = json!({"type":"compaction","id":"cmp_test","encrypted_content":"opaque", "future_field":{"v":1}});
        let mut collector = Collector::default();
        collector
            .accept(&mut json!({"type":"response.output_item.done","item":item}))
            .unwrap();
        let mut terminal = json!({"type":"response.completed","response":{"id":"r","usage":{"input_tokens":4,"output_tokens":2,"total_tokens":6}}});
        let summary = collector.accept(&mut terminal).unwrap().unwrap();
        assert_eq!(terminal["response"]["output"], json!([item]));
        assert_eq!(summary.usage.unwrap().cached_input_tokens, None);
        assert!(
            Collector::default()
                .accept(&mut json!({"type":"response.completed","response":{"output":[]}}))
                .is_err()
        );
        assert_eq!(Collector::default().accept(&mut json!({"type":"response.failed","response":{"usage":{"input_tokens":4,"output_tokens":2,"total_tokens":6}}})).unwrap().unwrap().usage.unwrap().total_tokens, 6);
    }
    #[test]
    fn json_compaction_response_is_wrapped_as_completed_event() {
        let response = json!({
            "object": "response.compaction",
            "id": "cmp_response",
            "output": [{"type":"compaction","encrypted_content":"opaque"}]
        });
        let (event, summary) = json_compaction_event(response, Default::default()).unwrap();
        assert_eq!(event["type"], "response.completed");
        assert_eq!(event["response"]["status"], "completed");
        assert_eq!(
            event["response"]["output"][0]["encrypted_content"],
            "opaque"
        );
        assert_eq!(summary.outcome, "completed");
    }
    #[test]
    fn compaction_preserves_typed_tool_ids_and_opaque_fields() {
        let request = Request::parse(json!({"model":"m","input":"test"})).unwrap();
        let history = vec![
            json!({"type":"custom_tool_call","id":"ctc_first","call_id":"call_old",
                "name":"exec","input":"code","encrypted_content":"opaque",
                "internal_chat_message_metadata_passthrough":{"turn_id":"original"}}),
            json!({"type":"custom_tool_call_output","id":"ctco_old","call_id":"call_old","output":"result"}),
            json!({"type":"custom_tool_call","id":"ctc_valid","call_id":"call_valid","name":"exec","input":"code"}),
            json!({"type":"tool_search_call","id":"tsc_valid","execution":"client","call_id":"call_search_valid","arguments":{}}),
            json!({"type":"function_call","id":"fc_valid","call_id":"call_function","name":"echo","arguments":"{}"}),
            json!({"type":"compaction","id":"cmp_valid","encrypted_content":"opaque_compaction"}),
        ];
        let original = history.clone();
        let body = payload(&request, &history);
        assert!(matches!(body.input[0], Cow::Borrowed(_)));
        assert!(matches!(body.input[1], Cow::Borrowed(_)));
        let body = serde_json::to_value(body).unwrap();
        let mut expected = original.clone();
        expected.push(json!({"type":"compaction_trigger"}));
        assert_eq!(body["input"], json!(expected));
        assert_eq!(history, original);
    }

    #[test]
    fn standalone_fallback_preserves_opaque_history_and_filters_caller_fields() {
        // A context_compaction without a checkpoint is legal in a standalone
        // ledger but cannot use the ordinary generation projection.
        let request = Request::parse(json!({"model":"m", "input":[
            {"type":"context_compaction","id":"private-checkpoint"},
            {"role":"assistant","content":"answer","id":"private-id","encrypted_content":"opaque",
             "agent":{"id":"private-agent"},"internal_chat_message_metadata_passthrough":{"turn_id":"private-turn"}},
            {"type":"function_call","name":"echo","call_id":"c1","arguments":"{}","encrypted_function_args":["opaque-arg"]},
            {"type":"function_call_output","call_id":"c1","output":"ok"},
            {"type":"compaction_trigger"}
        ]})).unwrap();
        let mut body = payload(&request, &request.input);
        assert!(
            crate::profiles::oauth::official::project_compaction(
                &request,
                &request.input,
                &mut body.options
            )
            .is_none()
        );
        let sent = serde_json::to_value(body.filtered()).unwrap();
        assert!(!sent.to_string().contains("private-"));
        assert_eq!(sent["input"][1]["encrypted_content"], "opaque");
        assert_eq!(
            sent["input"][2]["encrypted_function_args"],
            json!(["opaque-arg"])
        );
        assert_eq!(sent["input"][3]["call_id"], "c1");
        assert_eq!(sent["input"][4]["type"], "compaction_trigger");
        assert_eq!(request.input[1]["id"], "private-id");
    }

    #[test]
    fn location_is_aligned_on_the_wire_before_the_single_trigger() {
        let location = crate::account_location::Location {
            timezone: "America/New_York".into(),
            country: "US".into(),
            ..Default::default()
        };
        let request = Request::parse(json!({"model":"m","tools":[{"type":"web_search"}],"input":[
            {"role":"user","content":"<environment_context><timezone>Asia/Shanghai</timezone></environment_context>"},
            {"role":"user","content":"Keep Asia/Shanghai here"},
            {"type":"compaction_trigger"}
        ]})).unwrap();
        let mut body = payload(&request, &request.input);
        let now = chrono::Utc::now();
        assert!(body.unchanged_input(&request.input));
        align_location(&mut body, &location, now);
        assert!(!body.unchanged_input(&request.input));
        assert!(matches!(body.input[1], Cow::Borrowed(_)));
        let body = serde_json::to_value(body).unwrap();
        assert_eq!(body["input"][2], location.time_item(now));
        assert_eq!(body["input"][3]["type"], "compaction_trigger");
        assert_eq!(
            body["tools"][0]["user_location"]["timezone"],
            "America/New_York"
        );
        assert!(body["input"][0].to_string().contains("America/New_York"));
        assert!(request.input[0].to_string().contains("Asia/Shanghai"));
        assert_eq!(body["input"][1], request.input[1]);
    }

    #[test]
    fn payload_keeps_history_and_options_without_duplicate_trigger_or_local_identity() {
        let request = Request::parse(json!({"model":"m","input":[{"role":"user","content":"secret"},{"type":"compaction_trigger"}],"thread_id":"local","prompt_cache_key":"routing", "store":true,"parallel_tool_calls":false,"tools":[{"type":"function","name":"f","parameters":{"type":"object"},"strict":true}],
            "metadata":{"user_id":"private"}, "client_metadata":{"custom_tag":"private"}})).unwrap();
        let body = serde_json::to_value(payload(&request, &request.input)).unwrap();
        assert_eq!(body["input"], json!(request.input));
        assert_eq!(body["tools"][0]["strict"], true);
        assert_eq!(body["parallel_tool_calls"], false);
        assert_eq!(body["store"], false);
        assert!(body.get("thread_id").is_none() && body.get("prompt_cache_key").is_none());
        assert!(body.get("metadata").is_none() && body.get("client_metadata").is_none());
        assert_eq!(request.metadata["user_id"], "private");
        assert_eq!(
            serde_json::to_value(payload(&request, &request.input[..1])).unwrap()["input"],
            body["input"]
        );
    }
}

//! Explicit remote compaction. In-memory payloads; native auth or standalone SIWC.
mod host;
mod plan;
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
    ) -> ExecutionOutcome {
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
        let mut body = payload(request, history);
        let location = if let Some(settings) = &self.proxy_settings {
            tokio::select! {
                _ = cancel.cancelled() => return ExecutionOutcome::failed(Error::new("REQUEST_CANCELLED", "压缩请求已取消。")),
                location = settings.resolve_location(job.account, false) => location,
            }
        } else {
            None
        };
        let (auth, hint) = tokio::select! {
            biased;
            _ = cancel.cancelled() => return ExecutionOutcome::failed(Error::new("REQUEST_CANCELLED", "压缩请求已取消。")),
            host = self.compaction_host(job, request, history, location.as_ref(), siwc.as_ref()) => match host {
                Ok(host) => host,
                Err(error) => return ExecutionOutcome::failed(error),
            }
        };
        if let Some(matched) = &hint {
            if let Some(effort) = &matched.inherited_effort {
                body.options["reasoning"]["effort"] = json!(effort);
            }
            if let Some(input) = request.matched_compaction_input(
                history,
                &mut body.options,
                matched.use_responses_lite,
            ) {
                body.input = input;
            }
        }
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
        let send = |client: reqwest::Client, url: url::Url, headers| async move {
            let headers = transport::prepare(
                job,
                request,
                &mut body.options,
                headers,
                transport::native_scope(request, hint.map(|h| h.thread)),
            )?;
            // One POST only. An interrupted/unknown result must never be replayed.
            let response = client
                .post(url)
                .headers(headers)
                .json(&body)
                .timeout(std::time::Duration::from_secs(300))
                .send()
                .await
                .map_err(crate::upstream::http_error)?;
            read(response, &outgoing, &cancellation, observation).await
        };
        let result = match auth {
            Some(auth) => {
                self.authenticated_http(job, ops, "responses", auth, cancel, send)
                    .await
            }
            None => {
                self.standalone_request(job, ops, "responses", cancel, send)
                    .await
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
            "service_tier",
            "include",
            "max_output_tokens",
            "metadata",
            "access_programs",
        ]
        .contains(&key.as_str())
    });
    body["model"] = json!(request.model);
    let mut input: Vec<_> = history
        .iter()
        .filter(|v| request.omitted.keep(v))
        .map(Cow::Borrowed)
        .collect();
    for item in &mut input {
        if matches!(
            item["type"].as_str(),
            Some("custom_tool_call" | "tool_search_call")
        ) && item["id"].as_str().is_some_and(|id| id.starts_with("fc_"))
        {
            // Earlier translated calls retained the native function ID. These
            // optional item IDs are invalid for the translated wire type. Keep
            // call_id and all opaque fields so existing chats can still compact.
            item.to_mut().as_object_mut().unwrap().remove("id");
        }
    }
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

fn upstream_failure(value: &Value) -> Error {
    context_limit(value)
        .or_else(|| super::siwc::usage_error(value))
        .unwrap_or_else(|| Error::new("UPSTREAM_REQUEST_FAILED", "上游远程压缩未完成。"))
}

// Only a structured code can confirm that the history was too long. Cap both
// the decoded error body and the time spent waiting for an optional diagnostic.
async fn rejection(response: reqwest::Response) -> Error {
    let status = response.status();
    let mut error = crate::upstream::status_error(status);
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        error.retry_after = crate::upstream::retry_after(response.headers());
    } else if matches!(status.as_u16(), 400 | 413 | 422) {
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
            context_limit(&serde_json::from_slice(&bytes).ok()?)
        };
        if let Ok(Some(limit)) =
            tokio::time::timeout(std::time::Duration::from_secs(1), diagnostic).await
        {
            return limit;
        }
    }
    error
}

#[derive(Default)]
struct Collector {
    items: Vec<Value>,
}
impl Collector {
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
                let mut response = event["response"].take();
                let error = upstream_failure(&response);
                let mut summary = crate::upstream::summary(&response, None);
                summary.outcome = "failed".into();
                summary.error_code = Some(error.code);
                summary.error_message = Some(error.message);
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
            Some("error") => return Err(upstream_failure(event)),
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
) -> Result<()> {
    if !response.status().is_success() {
        return Err(rejection(response).await);
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if crate::http_media::is_type(content_type, "application/json") {
        let mut document = Vec::new();
        let mut stream = crate::upstream::native_http_chunks(response)?;
        while let Some(chunk) = stream.next().await {
            document.extend_from_slice(&chunk?);
        }
        let response = serde_json::from_slice::<Value>(&document).map_err(|_| invalid())?;
        let (event, summary) = json_compaction_event(response)?;
        *observed = Some(summary);
        return send_terminal(event, 0, false, outgoing, cancel).await;
    }
    // The ChatGPT Codex endpoint currently omits Content-Type on some valid
    // streamed compaction responses. Treat an absent header as SSE and still
    // reject an explicitly incompatible media type.
    if !content_type.is_empty() && !crate::http_media::is_type(content_type, "text/event-stream") {
        return Err(invalid());
    }
    let mut stream = crate::upstream::native_http_chunks(response)?;
    let mut parser = crate::upstream::dispatch::Events::responses();
    let mut collector = Collector::default();
    let mut sequence = 0;
    while let Some(chunk) = stream.next().await {
        for mut event in parser.push(&chunk?)? {
            if let Some(summary) = collector.accept(&mut event)? {
                *observed = Some(summary);
                let sent_item = collector
                    .items
                    .iter()
                    .any(|item| item["type"] == "compaction");
                return send_terminal(event, sequence, sent_item, outgoing, cancel).await;
            }
            event["sequence_number"] = json!(sequence);
            sequence += 1;
            send_event(event, outgoing, cancel).await?;
        }
    }
    Err(invalid())
}

fn json_compaction_event(response: Value) -> Result<(Value, StreamSummary)> {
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
    let summary = Collector::default()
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
) -> Result<()> {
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
    send_event(event, outgoing, cancel).await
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
            let result = read(http.into(), &tx, &CancellationToken::new(), &mut observed).await;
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
    async fn response_media_type_variants_preserve_compaction_results() {
        let response = json!({
            "id":"cmp_response", "status":"completed",
            "output":[{"type":"compaction","encrypted_content":"opaque"}],
            "usage":{"input_tokens":4,"output_tokens":2,"total_tokens":6}
        });
        for (content_type, is_json) in [
            (Some("Application/JSON; charset=utf-8"), true),
            (Some("Text/Event-Stream"), false),
            (Some("TEXT/EVENT-STREAM ; charset=utf-8"), false),
            (None, false),
        ] {
            let body = if is_json {
                response.to_string()
            } else {
                format!(
                    "\u{feff}data: {}\r\r",
                    json!({"type":"response.completed","response":response})
                )
            };
            let mut builder = axum::http::Response::builder();
            if let Some(content_type) = content_type {
                builder = builder.header("content-type", content_type);
            }
            let http = reqwest::Response::from(builder.body(reqwest::Body::from(body)).unwrap());
            let (tx, mut rx) = mpsc::channel(8);
            let mut observed = None;
            read(http, &tx, &CancellationToken::new(), &mut observed)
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
        ] {
            let response = axum::http::Response::builder()
                .status(status)
                .body(reqwest::Body::from(document.to_string()))
                .unwrap();
            let error = rejection(response.into()).await;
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
        let (json_event, json_summary) = json_compaction_event(response).unwrap();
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
            let error = read(http, &tx, &CancellationToken::new(), &mut observed)
                .await
                .unwrap_err();
            assert_eq!(error.retry_after, expected);
            assert!(!error.message.contains("private body"));
            assert!(observed.is_none() && rx.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn incompatible_response_media_type_prefixes_are_rejected() {
        for content_type in ["text/event-streaming", "application/jsonp"] {
            let http = reqwest::Response::from(
                axum::http::Response::builder()
                    .header("content-type", content_type)
                    .body(reqwest::Body::from("{}"))
                    .unwrap(),
            );
            let (tx, _) = mpsc::channel(8);
            let mut observed = None;
            assert_eq!(
                read(http, &tx, &CancellationToken::new(), &mut observed)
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
        let (event, summary) = json_compaction_event(response).unwrap();
        assert_eq!(event["type"], "response.completed");
        assert_eq!(event["response"]["status"], "completed");
        assert_eq!(
            event["response"]["output"][0]["encrypted_content"],
            "opaque"
        );
        assert_eq!(summary.outcome, "completed");
    }
    #[test]
    fn compaction_omits_only_function_ids_on_previously_translated_calls() {
        let request = Request::parse(json!({"model":"m","input":"test"})).unwrap();
        let history = vec![
            json!({"type":"custom_tool_call","id":"fc_old","call_id":"call_old",
                "name":"exec","input":"code","encrypted_content":"opaque",
                "internal_chat_message_metadata_passthrough":{"turn_id":"original"}}),
            json!({"type":"custom_tool_call_output","id":"ctco_old","call_id":"call_old","output":"result"}),
            json!({"type":"custom_tool_call","id":"ctc_valid","call_id":"call_valid","name":"exec","input":"code"}),
            json!({"type":"tool_search_call","id":"fc_search","execution":"client","call_id":"call_search","arguments":{}}),
            json!({"type":"tool_search_call","id":"tsc_valid","execution":"client","call_id":"call_search_valid","arguments":{}}),
            json!({"type":"function_call","id":"fc_valid","call_id":"call_function","name":"echo","arguments":"{}"}),
            json!({"type":"compaction","id":"cmp_valid","encrypted_content":"opaque_compaction"}),
        ];
        let original = history.clone();
        let body = payload(&request, &history);
        assert!(matches!(body.input[0], Cow::Owned(_)));
        assert!(matches!(body.input[1], Cow::Borrowed(_)));
        let body = serde_json::to_value(body).unwrap();
        let mut expected = original.clone();
        for index in [0, 3] {
            expected[index].as_object_mut().unwrap().remove("id");
        }
        expected.push(json!({"type":"compaction_trigger"}));
        assert_eq!(body["input"], json!(expected));
        assert_eq!(history, original);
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
        align_location(&mut body, &location, now);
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
        let request = Request::parse(json!({"model":"m","input":[{"role":"user","content":"secret"},{"type":"compaction_trigger"}],"thread_id":"local","prompt_cache_key":"routing", "store":true,"parallel_tool_calls":false,"tools":[{"type":"function","name":"f","parameters":{"type":"object"},"strict":true}]})).unwrap();
        let body = serde_json::to_value(payload(&request, &request.input)).unwrap();
        assert_eq!(body["input"], json!(request.input));
        assert_eq!(body["tools"][0]["strict"], true);
        assert_eq!(body["parallel_tool_calls"], false);
        assert_eq!(body["store"], false);
        assert!(body.get("thread_id").is_none() && body.get("prompt_cache_key").is_none());
        assert_eq!(
            serde_json::to_value(payload(&request, &request.input[..1])).unwrap()["input"],
            body["input"]
        );
    }
}

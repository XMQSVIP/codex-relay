//! Standalone desktop Images API. Native auth resolves the account; image HTTP
//! uses its provider and proxy without changing the Responses transport.
use crate::{
    admin::AdminState,
    error::{Error, Result},
    execution::RequestContext,
    inference::{CancelOnDrop, RequestJob},
    operations::{ClientAccess, Feature, RequestClass, RoutingRequest},
};
use axum::{
    body::{Bytes, to_bytes},
    extract::{Extension, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::TryStreamExt;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

const LIMIT: usize = 32 * 1024 * 1024;
pub(crate) const RESPONSE_LIMIT: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy)]
pub(crate) enum Operation {
    Generate,
    Edit,
}
impl Operation {
    pub(crate) fn path(self) -> &'static str {
        match self {
            Self::Generate => "images/generations",
            Self::Edit => "images/edits",
        }
    }
    pub(crate) fn action(self) -> &'static str {
        match self {
            Self::Generate => "images.generations",
            Self::Edit => "images.edits",
        }
    }
    fn class(self) -> RequestClass {
        match self {
            Self::Generate => RequestClass::ImageGeneration,
            Self::Edit => RequestClass::ImageEdit,
        }
    }
}
pub(crate) struct ImageRequest {
    pub stream: bool,
    pub operation: Operation,
    pub model: String,
    pub content_type: String,
    pub body: Bytes,
}
pub(crate) struct ImageResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
    pub value: Value,
}
impl ImageResponse {
    pub(crate) fn error(&self) -> Option<Error> {
        (!self.status.is_success()).then(|| {
            crate::upstream::QuotaScope::from_headers(&self.headers)
                .response_error(self.status, &self.value)
        })
    }
    fn response(self) -> Response {
        let mut response = (self.status, self.body).into_response();
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/json"),
        );
        for name in [
            "retry-after",
            "x-codex-imagegen-request-id",
            "x-codex-relay-upstream-transport",
        ] {
            if let Some(value) = self.headers.get(name) {
                response.headers_mut().insert(name, value.clone());
            }
        }
        response
    }
}
fn invalid(message: &str) -> Error {
    Error::new("INVALID_INPUT", message)
}

// Only rebuild a multipart upload when its model actually changes. Use the
// same field parser as admission so identical text in a file or prompt is safe.
pub(crate) async fn map_multipart(body: Bytes, content_type: &str, target: &str) -> Result<Bytes> {
    let malformed = |_| invalid("图片编辑 multipart 格式无效。");
    let boundary = multer::parse_boundary(content_type).map_err(malformed)?;
    let mut output = Vec::with_capacity(body.len());
    let stream =
        futures_util::stream::once(std::future::ready(Ok::<_, std::convert::Infallible>(body)));
    let mut multipart = multer::Multipart::new(stream, &boundary);
    let delimiter = format!("--{boundary}");
    while let Some(mut field) = multipart.next_field().await.map_err(malformed)? {
        let model = field.name() == Some("model");
        output.extend_from_slice(delimiter.as_bytes());
        output.extend_from_slice(b"\r\n");
        for (name, value) in field.headers() {
            if model && name == header::CONTENT_LENGTH {
                continue;
            }
            output.extend_from_slice(name.as_str().as_bytes());
            output.extend_from_slice(b": ");
            output.extend_from_slice(value.as_bytes());
            output.extend_from_slice(b"\r\n");
        }
        output.extend_from_slice(b"\r\n");
        if model {
            output.extend_from_slice(target.as_bytes());
        } else {
            while let Some(chunk) = field.chunk().await.map_err(malformed)? {
                output.extend_from_slice(&chunk);
            }
        }
        output.extend_from_slice(b"\r\n");
    }
    output.extend_from_slice(delimiter.as_bytes());
    output.extend_from_slice(b"--\r\n");
    if output.len() > LIMIT {
        return Err(Error::new(
            "PAYLOAD_TOO_LARGE",
            "映射后的图片请求超过 32 MiB。",
        ));
    }
    Ok(output.into())
}

impl ImageRequest {
    async fn map_model(
        &mut self,
        state: &AdminState,
        access: &ClientAccess,
        context: &mut RequestContext,
    ) -> Result<()> {
        if let Some(target) = state.operations.mapped_model(access, &self.model)? {
            self.body = if crate::http_media::is_json(&self.content_type) {
                let mut value: Value = serde_json::from_slice(&self.body)?;
                value["model"] = json!(target);
                serde_json::to_vec(&value)?.into()
            } else {
                map_multipart(self.body.clone(), &self.content_type, &target).await?
            };
            context.original_model = Some(std::mem::replace(&mut self.model, target));
        }
        Ok(())
    }

    async fn parse(request: Request, operation: Operation) -> Result<Self> {
        let encoding = crate::http_media::content_encoding(request.headers())?.trim();
        if !encoding.is_empty() && !encoding.eq_ignore_ascii_case("identity") {
            return Err(Error::new(
                "UNSUPPORTED_MEDIA_TYPE",
                "图片接口暂不接受压缩请求体。",
            ));
        }
        let content_type = request
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let mut body = to_bytes(request.into_body(), LIMIT)
            .await
            .map_err(|_| Error::new("PAYLOAD_TOO_LARGE", "图片请求超过 32 MiB 或读取失败。"))?;
        let mut fields = serde_json::Map::new();
        let mut images = 0;
        if content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .eq_ignore_ascii_case("application/json")
        {
            fields = serde_json::from_slice::<Value>(&body)
                .map_err(|_| invalid("图片请求不是有效 JSON。"))?
                .as_object()
                .cloned()
                .ok_or_else(|| invalid("图片请求必须是 JSON 对象。"))?;
            // Authorize and forward the same model even when incoming JSON has
            // duplicate keys. Multipart bytes (including file boundaries) stay exact.
            body = serde_json::to_vec(&fields)?.into();
            images = usize::from(
                fields
                    .get("image")
                    .or_else(|| fields.get("images"))
                    .is_some_and(|v| !v.is_null()),
            );
        } else if matches!(operation, Operation::Edit) {
            let boundary = multer::parse_boundary(&content_type).map_err(|_| {
                Error::new(
                    "UNSUPPORTED_MEDIA_TYPE",
                    "图片编辑须使用 JSON 或 multipart/form-data。",
                )
            })?;
            let stream = futures_util::stream::once(std::future::ready(Ok::<
                _,
                std::convert::Infallible,
            >(body.clone())));
            let mut multipart = multer::Multipart::new(stream, boundary);
            let mut count = 0;
            while let Some(field) = multipart
                .next_field()
                .await
                .map_err(|_| invalid("图片编辑 multipart 格式无效。"))?
            {
                count += 1;
                if count > 64 {
                    return Err(invalid("图片编辑字段过多。"));
                }
                let name = field.name().unwrap_or("").to_owned();
                let data = field
                    .bytes()
                    .await
                    .map_err(|_| invalid("图片编辑字段无法读取。"))?;
                if matches!(name.as_str(), "image" | "image[]" | "images" | "images[]") {
                    if data.is_empty() {
                        return Err(invalid("上传图片不能为空。"));
                    }
                    images += 1;
                } else if matches!(name.as_str(), "model" | "prompt" | "stream") {
                    let text = std::str::from_utf8(&data)
                        .map_err(|_| invalid("图片参数须为 UTF-8 文本。"))?;
                    let value = if name == "stream" {
                        serde_json::from_str(text).map_err(|_| invalid("stream 必须为布尔值。"))?
                    } else {
                        json!(text)
                    };
                    if fields.insert(name, value).is_some() {
                        return Err(invalid("图片参数不可重复。"));
                    }
                }
            }
        } else {
            return Err(Error::new(
                "UNSUPPORTED_MEDIA_TYPE",
                "图片生成须使用 application/json。",
            ));
        }
        let model = fields
            .get("model")
            .and_then(Value::as_str)
            .filter(|model| crate::provider::valid_model_id(model))
            .ok_or_else(|| invalid("请提供有效的图片 model。"))?
            .to_owned();
        if !fields
            .get("prompt")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty() && s.chars().count() <= 32_000)
        {
            return Err(invalid("prompt 须为 1–32000 字符的文本。"));
        }
        let stream = match fields.get("stream") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(value)) => *value,
            _ => return Err(invalid("stream 必须为布尔值。")),
        };
        if matches!(operation, Operation::Edit) && images == 0 {
            return Err(invalid("图片编辑缺少输入图片。"));
        }
        Ok(Self {
            stream,
            operation,
            model,
            content_type,
            body,
        })
    }
}

pub(crate) async fn generate(
    State(state): State<Arc<AdminState>>,
    Extension(access): Extension<ClientAccess>,
    Extension(context): Extension<RequestContext>,
    request: Request,
) -> Response {
    handle(state, access, context, request, Operation::Generate).await
}
pub(crate) async fn edit(
    State(state): State<Arc<AdminState>>,
    Extension(access): Extension<ClientAccess>,
    Extension(context): Extension<RequestContext>,
    request: Request,
) -> Response {
    handle(state, access, context, request, Operation::Edit).await
}
pub(crate) fn reject(
    state: &AdminState,
    access: &ClientAccess,
    context: &RequestContext,
    operation: Operation,
    model: Option<&str>,
    error: Error,
) -> Response {
    let error = state
        .operations
        .record_client_rejection(context, access, operation.action(), model, &error)
        .err()
        .unwrap_or(error);
    crate::client_api::client_error(error)
}

async fn handle(
    state: Arc<AdminState>,
    access: ClientAccess,
    mut context: RequestContext,
    request: Request,
    operation: Operation,
) -> Response {
    let mut request = match ImageRequest::parse(request, operation).await {
        Ok(request) => request,
        Err(error) => return reject(&state, &access, &context, operation, None, error),
    };
    if context.admission.is_none()
        && let Err(error) = request.map_model(&state, &access, &mut context).await
    {
        return reject(
            &state,
            &access,
            &context,
            operation,
            Some(&request.model),
            error,
        );
    }
    let model = request.model.clone();
    let lease = match if let Some(lease) = context.take_admission() {
        Ok(lease)
    } else {
        state
            .operations
            .acquire_sized(
                &access,
                RoutingRequest {
                    id: context.id,
                    endpoint: context.endpoint.clone(),
                    client_transport: Some(if request.stream { "sse" } else { "http" }.into()),
                    streaming: request.stream,
                    model: model.clone(),
                    original_model: context.original_model.clone(),
                    user_agent: context.user_agent.clone(),
                    subagent_kind: context.subagent_kind.clone(),
                    class: operation.class(),
                    features: if matches!(operation, Operation::Edit) {
                        vec![Feature::ImageGeneration, Feature::ImageInput]
                    } else {
                        vec![Feature::ImageGeneration]
                    },
                    ..Default::default()
                },
                None,
                request.body.len(),
            )
            .await
    } {
        Ok(lease) => lease,
        Err(error) => {
            let _ = state.operations.record_client_rejection(
                &context,
                &access,
                operation.action(),
                Some(&model),
                &error,
            );
            return crate::client_api::client_error(error);
        }
    };
    let access = lease.dispatched_access(access);
    let account = lease.account_id.expect("inference selects an account");
    let provider = lease
        .provider
        .clone()
        .expect("inference selects a provider");
    let cancel = state.shutdown.child_token();
    let guard = CancelOnDrop(cancel.clone());
    let registration = match state.profiles.register_inference(account, cancel.clone()) {
        Ok(registration) => registration,
        Err(error) => {
            let _ = lease.complete::<()>(Err(error.clone()));
            return crate::client_api::client_error(error);
        }
    };
    let job = RequestJob {
        request_id: lease.request_id(),
        account,
        access,
        provider,
        model,
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    state.tasks.clone().spawn(async move {
        let _registration = registration;
        let mut output = ImageOutput {
            head: Some(tx),
            stream: None,
            completed_usage: None,
        };
        let work = async {
            state.check_route_loop(&job.provider.base_url).await?;
            state
                .profiles
                .image_request(
                    &job,
                    &state.operations,
                    &request,
                    cancel.clone(),
                    &mut output,
                )
                .await
        };
        let result = work.await;
        let _ = lease.finish_image(&result, output.completed_usage.as_ref());
        let delivered = output.finish(result).await;
        let _ = state.operations.record_delivery(context.id, delivered);
    });
    match rx.await {
        Ok(Delivery::Full(response)) => response,
        Ok(Delivery::Stream(headers, rx)) => {
            let stream = futures_util::stream::unfold((rx, guard), |(mut rx, guard)| async move {
                rx.recv().await.map(|value| (value, (rx, guard)))
            });
            (headers, axum::body::Body::from_stream(stream)).into_response()
        }
        Err(_) => crate::client_api::client_error(Error::new(
            "UPSTREAM_REQUEST_FAILED",
            "图片请求没有返回终态。",
        )),
    }
}
type Chunk = Result<Bytes>;
enum Delivery {
    Full(Response),
    Stream(HeaderMap, tokio::sync::mpsc::Receiver<Chunk>),
}
pub(crate) struct ImageOutput {
    head: Option<tokio::sync::oneshot::Sender<Delivery>>,
    stream: Option<tokio::sync::mpsc::Sender<Chunk>>,
    // Survives cancellation of forward() between the terminal event and EOF.
    // Some(null) means the image completed without reporting token counts.
    completed_usage: Option<Value>,
}
impl ImageOutput {
    pub(crate) async fn forward(
        &mut self,
        response: reqwest::Response,
        operation: Operation,
    ) -> Result<ImageResponse> {
        self.forward_with_transport(response, operation, "direct-http")
            .await
    }
    pub(crate) async fn forward_with_transport(
        &mut self,
        response: reqwest::Response,
        operation: Operation,
        transport: &'static str,
    ) -> Result<ImageResponse> {
        if !response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|h| h.to_str().ok())
            .is_some_and(|s| crate::http_media::is_type(s, "text/event-stream"))
        {
            return Err(Error::new(
                "UPSTREAM_INVALID_RESPONSE",
                "图片上游没有返回 SSE。",
            ));
        }
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("text/event-stream"),
        );
        headers.insert(
            "x-codex-relay-upstream-transport",
            header::HeaderValue::from_static(transport),
        );
        if let Some(id) = response.headers().get("x-codex-imagegen-request-id") {
            headers.insert("x-codex-imagegen-request-id", id.clone());
        }
        let status = response.status();
        let upstream_headers = response.headers().clone();
        let mut chunks = crate::upstream::native_http_chunks(response)?;
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        self.stream = Some(tx.clone());
        self.head
            .take()
            .expect("single image response")
            .send(Delivery::Stream(headers, rx))
            .map_err(|_| Error::new("STREAM_CONSUMER_CLOSED", "客户端已断开。"))?;
        let mut events = crate::upstream::dispatch::Events::default();
        let mut total = 0usize;
        let expected = match operation {
            Operation::Edit => "image_edit.completed",
            Operation::Generate => "image_generation.completed",
        };
        while let Some(chunk) = chunks.try_next().await? {
            total = total.saturating_add(chunk.len());
            if total > RESPONSE_LIMIT {
                return Err(Error::new("PAYLOAD_TOO_LARGE", "上游图片流超过 64 MiB。"));
            }
            let mut failed = false;
            for mut event in events.push(&chunk)? {
                if event["type"] == expected
                    && event["b64_json"].as_str().is_some_and(|v| !v.is_empty())
                    && event["error"].is_null()
                {
                    self.completed_usage = Some(event["usage"].take());
                }
                failed |= event["type"] == "error" || !event["error"].is_null();
            }
            crate::upstream::dispatch::send(&tx, Ok(chunk)).await?;
            if failed {
                return Err(Error::new("UPSTREAM_IMAGE_FAILED", "上游图片流返回错误。"));
            }
        }
        let usage = self.completed_usage.take().ok_or_else(|| {
            Error::new("UPSTREAM_INVALID_RESPONSE", "上游图片流缺少完整图片终态。")
        })?;
        Ok(ImageResponse {
            status,
            headers: upstream_headers,
            body: Bytes::new(),
            value: json!({"usage":usage}),
        })
    }
    async fn finish(self, result: Result<ImageResponse>) -> bool {
        if let Some(head) = self.head {
            let response = match result {
                Ok(response) => response.response(),
                Err(error) => crate::client_api::client_error(error),
            };
            return head.send(Delivery::Full(response)).is_ok();
        }
        if let Some(tx) = self.stream {
            if let Err(error) = result {
                let _ = crate::upstream::dispatch::send(&tx, Err(error)).await;
            }
            return !tx.is_closed();
        }
        false
    }
}

pub(crate) async fn read_response(response: reqwest::Response) -> Result<ImageResponse> {
    let status = response.status();
    let headers = response.headers().clone();
    let data = crate::codex_http::read_limited(response, RESPONSE_LIMIT)
        .await
        .map_err(|error| {
            if error.code == "PAYLOAD_TOO_LARGE" {
                Error::new("PAYLOAD_TOO_LARGE", "上游图片结果超过 64 MiB。")
            } else {
                error
            }
        })?;
    let value = serde_json::from_slice::<Value>(&data).unwrap_or_else(|_| json!({"error":{"code":"IMAGE_UPSTREAM_HTTP","message":format!("上游图片接口返回 HTTP {}，响应不是 JSON。", status.as_u16())}}));
    if status.is_success()
        && !value["data"].as_array().is_some_and(|a| {
            !a.is_empty()
                && a.iter().all(|i| {
                    i["b64_json"].as_str().is_some_and(|s| !s.is_empty())
                        || i["url"].as_str().is_some_and(|s| !s.is_empty())
                })
        })
    {
        return Err(Error::new(
            "UPSTREAM_INVALID_RESPONSE",
            "上游图片接口未返回有效图片结果。",
        ));
    }
    let body = serde_json::to_vec(&value)?.into();
    Ok(ImageResponse {
        status,
        headers,
        body,
        value,
    })
}
pub(crate) fn http_error(error: reqwest::Error) -> Error {
    if error.is_timeout() {
        Error::new("UPSTREAM_TIMEOUT", "图片服务请求超时。")
    } else {
        Error::new("UPSTREAM_CONNECTION_FAILED", "图片服务连接失败。")
    }
}
pub(crate) const TIMEOUT: Duration = Duration::from_secs(1800);

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn direct_image_decodes_zstd_results_and_errors_and_rejects_truncation() {
        for (status, value) in [
            (
                200,
                json!({"data":[{"b64_json":"abc"}],"usage":{"input_tokens":7}}),
            ),
            (400, json!({"error":{"code":"bad_image"}})),
        ] {
            let mut bytes = zstd::encode_all(value.to_string().as_bytes(), 1).unwrap();
            let response = |bytes: Vec<u8>| {
                axum::http::Response::builder()
                    .status(status)
                    .header(header::CONTENT_ENCODING, "zstd")
                    .header("x-codex-imagegen-request-id", "fixture")
                    .body(reqwest::Body::from(bytes))
                    .unwrap()
                    .into()
            };
            let result = read_response(response(bytes.clone())).await.unwrap();
            assert_eq!(result.status.as_u16(), status);
            assert_eq!(result.value, value);
            let downstream = result.response();
            assert!(!downstream.headers().contains_key(header::CONTENT_ENCODING));
            assert_eq!(
                downstream.headers()["x-codex-imagegen-request-id"],
                "fixture"
            );
            bytes.pop();
            let error = read_response(response(bytes)).await.err().unwrap();
            assert_eq!(error.code, "UPSTREAM_INVALID_RESPONSE");
        }
    }

    #[tokio::test]
    async fn compressed_edit_delivers_preview_before_eof_and_records_usage() {
        use std::io::Write;
        let (head, client) = tokio::sync::oneshot::channel();
        let mut output = ImageOutput {
            head: Some(head),
            stream: None,
            completed_usage: None,
        };
        let (tx, chunks) = tokio::sync::mpsc::channel::<std::io::Result<Bytes>>(1);
        let body = reqwest::Body::wrap_stream(tokio_stream::wrappers::ReceiverStream::new(chunks));
        let response = axum::http::Response::builder()
            .header(header::CONTENT_ENCODING, "gzip")
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(body)
            .unwrap();
        let work = output.forward(response.into(), Operation::Edit);
        let consume = async {
            let Delivery::Stream(headers, mut rx) = client.await.unwrap() else {
                panic!()
            };
            assert!(!headers.contains_key(header::CONTENT_ENCODING));
            let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            let preview = b"data: {\"type\":\"image_edit.partial_image\",\"b64_json\":\"abc\"}\n\n";
            gzip.write_all(preview).unwrap();
            gzip.flush().unwrap();
            tx.send(Ok(std::mem::take(gzip.get_mut()).into()))
                .await
                .unwrap();
            let mut received = Vec::new();
            while received.len() < preview.len() {
                received.extend_from_slice(&rx.recv().await.unwrap().unwrap());
            }
            assert_eq!(received, preview);
            gzip.write_all(b"data: {\"type\":\"image_edit.completed\",\"b64_json\":\"def\",\"usage\":{\"output_tokens\":9}}\n\n").unwrap();
            tx.send(Ok(gzip.finish().unwrap().into())).await.unwrap();
            drop(tx);
            rx.recv().await.unwrap().unwrap();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(work, consume)
        })
        .await
        .unwrap();
        assert_eq!(result.unwrap().value["usage"]["output_tokens"], 9);
    }

    #[tokio::test]
    async fn disconnect_before_image_eof_preserves_only_confirmed_completion_and_usage() {
        for (operation, event, outcome, tokens) in [
            (
                Operation::Generate,
                json!({"type":"image_generation.partial_image","b64_json":"abc"}),
                "cancelled",
                None,
            ),
            (
                Operation::Generate,
                json!({"type":"image_generation.completed","b64_json":"abc","usage":{"input_tokens":13,"output_tokens":7}}),
                "completed",
                Some((13, 7)),
            ),
            (
                Operation::Edit,
                json!({"type":"image_edit.completed","b64_json":"abc"}),
                "completed",
                None,
            ),
            (
                Operation::Edit,
                json!({"type":"image_edit.completed","b64_json":""}),
                "cancelled",
                None,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let ops = crate::operations::Operations::open(dir.path()).unwrap();
            let lease = ops
                .begin(None, None, "inference", operation.action(), true)
                .unwrap();
            let (head, mut client) = tokio::sync::oneshot::channel();
            let mut output = ImageOutput {
                head: Some(head),
                stream: None,
                completed_usage: None,
            };
            let (sender, chunks) = tokio::sync::mpsc::channel(1);
            let bytes = Bytes::from(format!("data: {event}\n\n"));
            sender
                .try_send(Ok::<_, std::io::Error>(bytes.clone()))
                .unwrap();
            let body =
                reqwest::Body::wrap_stream(tokio_stream::wrappers::ReceiverStream::new(chunks));
            let response = axum::http::Response::builder()
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(body)
                .unwrap();
            {
                // Model the cancellation branch in standalone_request dropping the
                // HTTP future while the sender is deliberately keeping SSE open.
                let work = output.forward(reqwest::Response::from(response), operation);
                tokio::pin!(work);
                assert!(futures_util::poll!(&mut work).is_pending());
                let Delivery::Stream(_, mut rx) = client.try_recv().unwrap() else {
                    panic!()
                };
                assert_eq!(rx.try_recv().unwrap().unwrap(), bytes);
            }
            assert!(sender.is_closed());
            let result = Err(Error::new("REQUEST_CANCELLED", "cancel"));
            lease
                .finish_image(&result, output.completed_usage.as_ref())
                .unwrap();
            assert!(!output.finish(result).await);
            let stats = ops.statistics(Default::default()).unwrap();
            let record = &stats["records"][0];
            assert_eq!(record["status"], "cancelled");
            assert_eq!(record["modelOutcome"], outcome);
            assert_eq!(record["failureStage"], "cancellation");
            assert_eq!(record["inputTokens"], json!(tokens.map(|v| v.0)));
            assert_eq!(record["outputTokens"], json!(tokens.map(|v| v.1)));
            assert_eq!(ops.snapshot()["active"], 0);
        }
    }

    fn request(content_type: &str, body: impl Into<axum::body::Body>) -> Request {
        Request::builder()
            .header(header::CONTENT_TYPE, content_type)
            .body(body.into())
            .unwrap()
    }

    #[tokio::test]
    async fn request_encoding_rejects_duplicates_and_accepts_case_insensitive_identity() {
        let raw = r#"{"model":"gpt-image-2","prompt":"puppy"}"#;
        let mut duplicate = request("application/json", raw);
        duplicate
            .headers_mut()
            .append(header::CONTENT_ENCODING, "identity".parse().unwrap());
        duplicate
            .headers_mut()
            .append(header::CONTENT_ENCODING, "gzip".parse().unwrap());
        assert!(
            matches!(ImageRequest::parse(duplicate, Operation::Generate).await, Err(error) if error.code == "UNSUPPORTED_MEDIA_TYPE")
        );
        let mut mixed_case = request("application/json", raw);
        mixed_case
            .headers_mut()
            .insert(header::CONTENT_ENCODING, "Identity".parse().unwrap());
        assert!(
            ImageRequest::parse(mixed_case, Operation::Generate)
                .await
                .is_ok()
        );
    }
    #[tokio::test]
    async fn image_requests_preserve_wire_bytes_and_reject_ambiguous_input() {
        let raw = r#"{ "model":"gpt-image-2", "prompt":"puppy", "background":"transparent", "quality":"auto" }"#;
        let parsed = ImageRequest::parse(request("application/json", raw), Operation::Generate)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&parsed.body).unwrap(),
            serde_json::from_str::<Value>(raw).unwrap()
        );
        assert_eq!(parsed.model, "gpt-image-2");
        for value in [
            json!({}),
            json!({"model":"gpt-image-2","prompt":""}),
            json!({"model":"gpt-image-2","prompt":"puppy","stream":42}),
            json!({"model":"gpt-image-2","prompt":"puppy","stream":"false"}),
        ] {
            assert!(
                ImageRequest::parse(
                    request("application/json", value.to_string()),
                    Operation::Generate
                )
                .await
                .is_err()
            );
        }
        let body = b"--fixture\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ngpt-image-2\r\n--fixture\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nedit\r\n--fixture\r\nContent-Disposition: form-data; name=\"image[]\"; filename=\"puppy.png\"\r\nContent-Type: image/png\r\n\r\n\x89PNG\0\xff\r\n--fixture--\r\n";
        let parsed = ImageRequest::parse(
            request("multipart/form-data; boundary=fixture", body.as_slice()),
            Operation::Edit,
        )
        .await
        .unwrap();
        assert_eq!(parsed.body.as_ref(), body);
        assert!(
            ImageRequest::parse(request("application/json", raw), Operation::Edit)
                .await
                .is_err()
        );
    }
}

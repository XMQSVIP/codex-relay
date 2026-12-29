//! Admission occurs once, before native-only validation. Direct traffic keeps upstream semantics.
use super::{
    bindings::{self, Binding},
    passthrough::{self, Payload},
    transport,
};
use crate::{
    admin::AdminState,
    error::{Error, Result},
    execution::{ExecutionOutcome, RequestContext},
    operations::{ClientAccess, Feature, Lease, RequestClass, RoutingRequest},
    provider::Execution,
};
use axum::{
    body::{Body, Bytes, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, Method, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::sync::mpsc;

pub(crate) struct Raw {
    pub method: Method,
    pub path: String,
    query: Option<String>,
    pending_request: Option<uuid::Uuid>,
    history_input: crate::responses::HistoryInput,
    pub headers: HeaderMap,
    body: Payload,
    pub value: Value,
}
pub(crate) fn has_routes(state: &AdminState, access: &ClientAccess) -> bool {
    access
        .scopes()
        .any(|s| state.operations.has_api_key_routes(s.group_id))
}
impl Raw {
    fn is_compaction(&self, context: &RequestContext) -> bool {
        self.path == "responses/compact"
            || (self.path == "responses"
                && (crate::responses::metadata_compaction(&self.value, context.identity_headers)
                    || self.value["input"]
                        .as_array()
                        .and_then(|items| items.last())
                        .is_some_and(|item| item["type"] == "compaction_trigger")))
    }

    fn total_timeout(&self, context: &RequestContext) -> Option<Duration> {
        // Only ordinary generation can run indefinitely while making progress.
        (self.method != Method::POST
            || self.path != "responses"
            || self.value["generate"] == false
            || self.is_compaction(context))
        .then_some(Duration::from_secs(1800))
    }

    pub(crate) fn admit_native(&mut self, context: &mut RequestContext, lease: Lease) {
        // Native routing rebuilds the fingerprints from its parsed history.
        let origin = std::mem::take(&mut self.history_input).into_replay_origin();
        context.admit(lease, origin);
    }

    pub(crate) fn json(path: &str, mut value: Value) -> Result<Self> {
        if let Some(o) = value.as_object_mut() {
            o.remove("type");
            o.remove("stream_id");
            o.remove("event_id");
        }
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
        Ok(Self {
            method: Method::POST,
            path: path.into(),
            query: None,
            pending_request: None,
            history_input: Default::default(),
            headers,
            body: Payload::Json(0),
            value,
        })
    }
    async fn map_model(
        &mut self,
        state: &AdminState,
        access: &ClientAccess,
        context: &mut RequestContext,
    ) -> Result<()> {
        let Some(source) = self.value["model"].as_str() else {
            return Ok(());
        };
        if let Some(target) = state.operations.mapped_model(access, source)? {
            let original = source.to_owned();
            self.body.materialize(&mut self.value).await?;
            if let Payload::Other(body) = &mut self.body {
                let content_type = self
                    .headers
                    .get(header::CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok())
                    .ok_or_else(|| super::invalid("缺少图片编辑 Content-Type。"))?;
                *body = crate::images::map_multipart(std::mem::take(body), content_type, &target)
                    .await?;
                self.headers.remove(header::CONTENT_LENGTH);
            }
            context.original_model = Some(original);
            self.value["model"] = Value::String(target);
        }
        Ok(())
    }
    async fn read(request: Request, path: String, direct: bool) -> Result<Self> {
        let (parts, body) = request.into_parts();
        let responses = matches!(path.as_str(), "responses" | "responses/compact");
        let bounded_body = |body| async move {
            to_bytes(body, crate::media::BODY_LIMIT)
                .await
                .map_err(|_| Error::new("PAYLOAD_TOO_LARGE", "请求正文超过 32 MiB。"))
        };
        let mut headers = parts.headers;
        let encoding = crate::http_media::content_encoding(&headers)?;
        let ct = headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let (body, value) = if crate::http_media::is_json(&ct) {
            let parsed = if responses {
                let limit = crate::responses::RequestLimit::from_request(&parts.extensions);
                if direct && passthrough::eligible(&body, encoding) {
                    passthrough::read(body, limit).await?
                } else {
                    (
                        Payload::Json(0),
                        crate::responses::read_body(body, encoding, limit).await?,
                    )
                }
            } else {
                (
                    Payload::Json(0),
                    crate::responses::decode_body(&bounded_body(body).await?, encoding)?,
                )
            };
            headers.remove(header::CONTENT_ENCODING);
            headers.remove(header::CONTENT_LENGTH);
            parsed
        } else if path == "images/edits" {
            if !encoding.trim().is_empty() && !encoding.trim().eq_ignore_ascii_case("identity") {
                return Err(Error::new(
                    "UNSUPPORTED_MEDIA_TYPE",
                    "multipart 图片编辑暂不接受压缩请求体。",
                ));
            }
            let body = bounded_body(body).await?;
            let boundary = multer::parse_boundary(&ct)
                .map_err(|_| super::invalid("图片编辑须为 JSON 或 multipart/form-data。"))?;
            let stream = futures_util::stream::once(std::future::ready(Ok::<
                _,
                std::convert::Infallible,
            >(body.clone())));
            let mut multipart = multer::Multipart::new(stream, boundary);
            let mut value = json!({});
            while let Some(field) = multipart
                .next_field()
                .await
                .map_err(|_| super::invalid("multipart 格式无效。"))?
            {
                let name = field.name().unwrap_or("").to_owned();
                if matches!(name.as_str(), "model" | "stream") {
                    if value.get(&name).is_some() {
                        return Err(super::invalid("图片参数不可重复。"));
                    }
                    let text = field
                        .text()
                        .await
                        .map_err(|_| super::invalid("图片参数无效。"))?;
                    value[&name] = if name == "stream" {
                        serde_json::from_str(&text)
                            .map_err(|_| super::invalid("stream 须为布尔值。"))?
                    } else {
                        json!(text)
                    };
                }
            }
            (Payload::Other(body), value)
        } else {
            return Err(Error::new("UNSUPPORTED_MEDIA_TYPE", "请求须为 JSON。"));
        };
        Ok(Self {
            method: parts.method,
            path,
            query: None,
            pending_request: None,
            history_input: Default::default(),
            headers,
            body,
            value,
        })
    }
}
fn bound_account(
    state: &AdminState,
    access: &ClientAccess,
    value: &Value,
    model: &str,
    compaction: bool,
) -> Result<(
    Option<uuid::Uuid>,
    crate::responses::HistoryInput,
    Option<uuid::Uuid>,
)> {
    let keys = crate::responses::Store::routing_keys(
        value["input"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default(),
    );
    let previous = value["previous_response_id"]
        .as_str()
        .map(|id| {
            if value["generate"] == false {
                bindings::lookup_route(&state.operations, access, id, "upstream")
            } else {
                bindings::continuation_route(&state.operations, access, id, "upstream")
            }
        })
        .transpose()?
        .flatten();
    let (pinned, input) = if let Some((group, previous)) = &previous {
        let bound = access.clone().narrow(*group);
        if previous.model != model {
            return Err(Error::new(
                "RESPONSE_CHAIN_MISMATCH",
                "更换模型需提交完整历史。",
            ));
        }
        state.operations.check_inference_route(
            previous.account,
            &bound,
            &previous.provider,
            model,
        )?;
        if crate::responses::history_account(
            &state.responses,
            &state.operations,
            access,
            value,
            &keys,
        )?
        .is_some_and(|id| id != previous.account)
        {
            return Err(Error::new(
                "RESPONSE_CHAIN_MISMATCH",
                "历史混合了不同账户的响应。",
            ));
        }
        (
            Some(previous.account),
            crate::responses::HistoryInput::encrypted(keys),
        )
    } else {
        crate::responses::route_account(
            &state.responses,
            &state.operations,
            access,
            value,
            keys,
            compaction,
        )?
    };
    Ok((pinned, input, previous.map(|(group, _)| group)))
}

/// Local prewarm has no model work and must not occupy a scheduling lease.
/// Prefer a native route when available, preserving existing response bindings.
pub(crate) fn native_prewarm_route(
    state: &AdminState,
    access: &ClientAccess,
    value: &Value,
) -> Result<Option<(uuid::Uuid, crate::provider::Provider)>> {
    let model = value["model"]
        .as_str()
        .ok_or_else(|| super::invalid("请提供有效的 model。"))?;
    if !access.allows(model) {
        return Err(Error::new("MODEL_NOT_ALLOWED", "此密钥未授权该模型。"));
    }
    if super::requirements::requires_direct(value) {
        return Ok(None);
    }
    let selected = if let Some(account) = bound_account(state, access, value, model, false)?.0 {
        let provider = state
            .operations
            .configured_provider(account)
            .ok_or_else(|| Error::new("ROUTE_CHANGED", "原响应路由已改变。"))?;
        (account, provider)
    } else {
        let mut selected = None;
        for scope in access.scopes().filter(|s| s.allows_here(model)) {
            match state
                .operations
                .native_inference_route(scope.group_id, model)
            {
                Ok(route) => {
                    selected = Some(route);
                    break;
                }
                Err(error) if error.code == "INFERENCE_DISABLED" => continue,
                Err(error) => return Err(error),
            }
        }
        let Some(selected) = selected else {
            return Ok(None);
        };
        selected
    };
    if selected.1.execution != Execution::Native {
        return Ok(None);
    }
    state
        .operations
        .check_inference_route(selected.0, access, &selected.1, model)?;
    Ok(Some(selected))
}

// A group with only direct routes has no native continuation to match.
// Keep just the original JSON while queued. If routes change, native execution
// still parses the full request and checks the continuation before submission.
fn native_preview(
    ops: &crate::operations::Operations,
    group: uuid::Uuid,
    value: &Value,
) -> Option<crate::responses::Request> {
    if !ops.has_native_routes(group) {
        return None;
    }
    let mut request = crate::responses::Request::parse(value.clone()).ok()?;
    // The continuation matcher hashes the same input before and after admission.
    crate::responses::normalize_effort_updates(&mut request.input);
    Some(request)
}

pub(crate) async fn prepare(
    state: &Arc<AdminState>,
    access: &ClientAccess,
    context: &RequestContext,
    raw: &mut Raw,
) -> Result<Lease> {
    // Recheck after the upload in case a native route was enabled meanwhile.
    if matches!(raw.body, Payload::Wire(..))
        && access
            .scopes()
            .any(|s| state.operations.has_native_routes(s.group_id))
    {
        raw.body.materialize(&mut raw.value).await?;
    }
    let model = raw.value["model"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 256)
        .ok_or_else(|| super::invalid("请提供有效的 model。"))?;
    if !access.allows(model) {
        return Err(Error::new("MODEL_NOT_ALLOWED", "此密钥未授权该模型。"));
    }
    let compaction = raw.is_compaction(context);
    let (pinned, input, group) = bound_account(state, access, &raw.value, model, compaction)?;
    let bound = group.map(|id| access.clone().narrow(id));
    let access = bound.as_ref().unwrap_or(access);
    raw.history_input = input;
    let mut features = vec![];
    let mut class = if raw.value["tools"].as_array().is_some_and(|v| !v.is_empty()) {
        RequestClass::Tools
    } else {
        RequestClass::Text
    };
    if raw.path.starts_with("images/") {
        features.push(Feature::ImageGeneration);
        class = if raw.path == "images/edits" {
            features.push(Feature::ImageInput);
            RequestClass::ImageEdit
        } else {
            RequestClass::ImageGeneration
        };
    } else {
        features = super::requirements::features(&raw.value);
    }
    if raw.path == "responses" && super::requirements::requires_direct(&raw.value) {
        class = RequestClass::HostedTools;
    }
    let (reasoning_effort, original_reasoning_effort) = if raw.path == "responses" {
        crate::responses::admission_reasoning_effort(&state.responses, access, &raw.value)
    } else {
        (
            raw.value["reasoning"]["effort"].as_str().map(str::to_owned),
            None,
        )
    };
    let native_request = if raw.path == "responses"
        && !matches!(raw.body, Payload::Wire(..))
        && crate::native_cache::enabled()
    {
        access
            .scopes()
            .find_map(|s| native_preview(&state.operations, s.group_id, &raw.value))
            .map(|mut request| {
                request.compact = compaction;
                if let Some(effort) = &reasoning_effort {
                    request.reasoning["effort"] = json!(effort);
                }
                crate::responses::affinity::apply(&mut request, context.identity_headers);
                request.native_observation = context.native_observation.clone();
                request
            })
    } else {
        None
    };
    let bytes = match (&mut raw.body, &native_request) {
        (Payload::Wire(body, _) | Payload::Other(body), _) => body.len(),
        (_, Some(request)) => request.body_bytes,
        (Payload::Json(size), None) => {
            *size = crate::media::json_size(&raw.value)?;
            *size
        }
    };
    let admission = state.operations.acquire_sized(
        access,
        RoutingRequest {
            id: context.id,
            model: model.into(),
            original_model: context.original_model.clone(),
            streaming: raw.value["stream"] == true,
            compaction: compaction.then(|| context.identity_headers.compaction_trigger(&raw.value)),
            endpoint: context.endpoint.clone(),
            client_transport: context.endpoint.as_ref().map(|_| {
                if context.websocket {
                    "ws"
                } else if raw.value["stream"] == true {
                    "sse"
                } else {
                    "http"
                }
                .into()
            }),
            original_reasoning_effort,
            reasoning_effort,
            service_tier: raw.value["service_tier"].as_str().map(str::to_owned),
            user_agent: context.user_agent.clone(),
            subagent_kind: crate::subagent::from_body(&raw.value)
                .or_else(|| context.subagent_kind.clone()),
            features,
            class,
            parent_affinity: native_request
                .as_ref()
                .and_then(|request| crate::responses::affinity::parent(context, request)),
            soft_affinity: if raw.path == "responses/compact"
                && crate::native_cache::enabled()
                && access
                    .scopes()
                    .any(|s| state.operations.has_native_routes(s.group_id))
            {
                let identity = crate::responses::affinity::identity::Body::parse(&raw.value)
                    .resolve(context.identity_headers);
                crate::responses::affinity::compaction_routing(identity)
            } else if crate::native_cache::enabled() || pinned.is_none() {
                native_request.as_ref().and_then(|request| {
                    crate::responses::affinity::routing(context, request, &request.input)
                })
            } else {
                None
            },
        },
        pinned,
        bytes,
    );
    if let Some(request) = native_request {
        state
            .profiles
            .continuation_admission(access, &request, &request.input, admission)
            .await
    } else {
        admission.await
    }
}
pub(crate) async fn middleware(
    State(state): State<Arc<AdminState>>,
    request: Request,
    next: Next,
) -> Response {
    let Some(access) = request.extensions().get::<ClientAccess>().cloned() else {
        return next.run(request).await;
    };
    if !has_routes(&state, &access) {
        return next.run(request).await;
    }
    let path = request
        .uri()
        .path()
        .trim_start_matches("/v1/")
        .trim_start_matches('/')
        .to_owned();
    let mut context = request
        .extensions()
        .get::<RequestContext>()
        .cloned()
        .unwrap_or_default();
    if matches!(*request.method(), Method::GET | Method::DELETE)
        && path.starts_with("responses/")
        && path != "responses/compact"
    {
        return match bindings::lookup_route(&state.operations, &access, &path[10..], "upstream") {
            Ok(Some((group, binding))) => {
                retrieve(state, access.narrow(group), context, request, path, binding).await
            }
            Ok(None) => next.run(request).await,
            Err(e) => crate::client_api::client_error(e),
        };
    }
    if request.method() != Method::POST
        || ![
            "responses",
            "responses/compact",
            "images/generations",
            "images/edits",
        ]
        .contains(&path.as_str())
    {
        return next.run(request).await;
    }
    let uri = request.uri().clone();
    let version = request.version();
    let mut extensions = request.extensions().clone();
    let direct = !access.fast_mode
        && !access
            .scopes()
            .any(|s| state.operations.has_native_routes(s.group_id));
    let mut raw = match Raw::read(request, path, direct).await {
        Ok(v) => v,
        Err(e) => return crate::client_api::client_error(e),
    };
    if matches!(raw.path.as_str(), "responses" | "responses/compact")
        && crate::attachments::references(&raw.value)
    {
        if let Err(error) = raw.body.materialize(&mut raw.value).await {
            return crate::client_api::client_error(error);
        }
        if let Err(error) = state.files.resolve(
            &access,
            &mut raw.value,
            &crate::responses::RequestLimit::from_request(&extensions),
        ) {
            return crate::client_api::client_error(error);
        }
    }
    if let Err(error) = raw.map_model(&state, &access, &mut context).await {
        let operation = match raw.path.as_str() {
            "images/generations" => crate::images::Operation::Generate,
            "images/edits" => crate::images::Operation::Edit,
            _ => return crate::client_api::client_error(error),
        };
        return crate::images::reject(
            &state,
            &access,
            &context,
            operation,
            raw.value["model"].as_str(),
            error,
        );
    }
    if ["responses", "responses/compact"].contains(&raw.path.as_str()) {
        access.apply_fast_mode(&mut raw.value);
    }
    let lease = match prepare(&state, &access, &context, &mut raw).await {
        Ok(v) => v,
        Err(e) => return crate::client_api::client_error(e),
    };
    if lease
        .provider
        .as_ref()
        .is_some_and(|p| p.execution == Execution::ApiKey)
    {
        return forward(state, access, context, raw, lease).await;
    }
    let body = if matches!(raw.path.as_str(), "responses" | "responses/compact") {
        if let Err(e) = raw.body.materialize(&mut raw.value).await {
            return crate::client_api::client_error(e);
        }
        extensions.insert(crate::responses::JsonBody(raw.value.take()));
        Bytes::new()
    } else {
        match raw.body.take().encode(&raw.value) {
            Ok(body) => body,
            Err(error) => return crate::client_api::client_error(error),
        }
    };
    raw.admit_native(&mut context, lease);
    let mut forwarded = Request::new(Body::from(body));
    *forwarded.method_mut() = raw.method;
    *forwarded.uri_mut() = uri;
    *forwarded.version_mut() = version;
    *forwarded.headers_mut() = raw.headers;
    drop(raw.value);
    *forwarded.extensions_mut() = extensions;
    forwarded.extensions_mut().insert(context.clone());
    let response = next.run(forwarded).await;
    if let Some(lease) = context.take_admission() {
        let _ = lease.complete::<()>(Err(super::invalid("原生请求校验失败。")));
    }
    response
}
async fn retrieve(
    state: Arc<AdminState>,
    access: ClientAccess,
    context: RequestContext,
    request: Request,
    path: String,
    binding: Binding,
) -> Response {
    let delete = request.method() == Method::DELETE;
    let streaming = !delete
        && request.uri().query().is_some_and(|query| {
            url::form_urlencoded::parse(query.as_bytes())
                .any(|(key, value)| key == "stream" && value == "true")
        });
    let work = async {
        state.operations.check_inference_route(
            binding.account,
            &access,
            &binding.provider,
            &binding.model,
        )?;
        let lease = state
            .operations
            .acquire_response_access(
                &access,
                RoutingRequest {
                    id: context.id,
                    model: binding.model.clone(),
                    endpoint: context.endpoint.clone(),
                    client_transport: Some(if streaming { "sse" } else { "http" }.into()),
                    streaming,
                    ..Default::default()
                },
                binding.account,
                delete,
            )
            .await?;
        Ok(lease)
    }
    .await;
    match work {
        Ok(lease) => {
            let (parts, _) = request.into_parts();
            forward(
                state,
                access,
                context,
                Raw {
                    method: parts.method,
                    path,
                    query: parts.uri.query().map(str::to_owned),
                    pending_request: binding.pending_request,
                    history_input: Default::default(),
                    headers: parts.headers,
                    body: Payload::Other(Bytes::new()),
                    value: json!({"model":binding.model}),
                },
                lease,
            )
            .await
        }
        Err(e) => crate::client_api::client_error(e),
    }
}

/// Incremental SSE observer. Forwarding does not depend on recognizing every event.
#[derive(Default)]
pub(crate) struct Events {
    frames: crate::sse::Frames,
    responses: bool,
    ended: bool,
}
impl Events {
    pub(crate) fn responses() -> Self {
        Self {
            responses: true,
            ..Self::default()
        }
    }
    // [DONE] ends the transport, but supplies neither a response nor usage.
    // Drain preceding events first, even when the marker shares their chunk.
    pub(crate) fn ended(&self) -> bool {
        self.ended
    }
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<Vec<Value>> {
        if self.ended {
            return Ok(Vec::new());
        }
        let frames = self
            .frames
            .push(
                bytes,
                if self.responses {
                    usize::MAX
                } else {
                    64 * 1024 * 1024
                },
            )
            .map_err(|_| Error::new("UPSTREAM_INVALID_RESPONSE", "上游事件过大。"))?;
        let mut out = vec![];
        for chunk in frames {
            if let Ok(text) = std::str::from_utf8(&chunk) {
                let mut lines = text.lines().filter_map(|line| {
                    line.strip_prefix("data:")
                        .map(|v| v.strip_prefix(' ').unwrap_or(v))
                });
                let Some(first) = lines.next() else { continue };
                let mut data = std::borrow::Cow::Borrowed(first);
                for line in lines {
                    data.to_mut().push('\n');
                    data.to_mut().push_str(line);
                }
                if self.responses && data.trim() == "[DONE]" {
                    self.ended = true;
                    break;
                }
                if let Ok(mut v) = parse_document(data.as_bytes()) {
                    // Some SSE producers carry the event type only in the
                    // event field. Explicit JSON types always take precedence.
                    if let Some(object) = v.as_object_mut()
                        && !object.contains_key("type")
                        && let Some(name) =
                            text.lines().rev().find_map(|s| s.strip_prefix("event:"))
                    {
                        let name = name.trim();
                        if name.starts_with("response.")
                            || name.starts_with("image_generation.")
                            || name.starts_with("image_edit.")
                            || name == "error"
                        {
                            object.insert("type".into(), name.into());
                        }
                    }
                    if self.responses && v.get("type").is_none() && v["error"].is_object() {
                        v["type"] = json!("error");
                    }
                    out.push(v);
                }
            }
        }
        Ok(out)
    }
}
pub(crate) fn parse_document(bytes: &[u8]) -> Result<Value> {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    // A deeply nested vendor value can fit by itself but exceed serde's depth
    // budget inside event/response envelopes. Split only the outer containers,
    // preserving the normal recursion guard on every child, with a fixed bound.
    fn parse(bytes: &[u8], envelopes: u8) -> serde_json::Result<Value> {
        use serde_json::value::RawValue;
        let error = match serde_json::from_slice(bytes) {
            Ok(v) => return Ok(v),
            Err(e) if envelopes > 0 && e.to_string().starts_with("recursion limit exceeded") => e,
            Err(e) => return Err(e),
        };
        match bytes.trim_ascii_start().first() {
            Some(b'{') => {
                let fields: std::collections::BTreeMap<String, &RawValue> =
                    serde_json::from_slice(bytes)?;
                let mut result = serde_json::Map::new();
                for (key, value) in fields {
                    result.insert(key, parse(value.get().as_bytes(), envelopes - 1)?);
                }
                Ok(Value::Object(result))
            }
            Some(b'[') => {
                let items: Vec<&RawValue> = serde_json::from_slice(bytes)?;
                items
                    .into_iter()
                    .map(|item| parse(item.get().as_bytes(), envelopes - 1))
                    .collect::<serde_json::Result<Vec<_>>>()
                    .map(Value::Array)
            }
            _ => Err(error),
        }
    }
    parse(bytes, 8)
        .map_err(|_| Error::new("UPSTREAM_INVALID_RESPONSE", "上游 JSON 无效或嵌套过深。"))
}

pub(crate) fn body_error(error: axum::Error) -> Error {
    let mut source: &(dyn std::error::Error + 'static) = &error;
    loop {
        if let Some(e) = source.downcast_ref::<Error>() {
            return e.clone();
        }
        let Some(next) = source.source() else { break };
        source = next;
    }
    Error::new("UPSTREAM_CONNECTION_FAILED", "上游响应中断；请求未重放。")
}

pub(crate) async fn forward(
    state: Arc<AdminState>,
    access: ClientAccess,
    context: RequestContext,
    mut raw: Raw,
    lease: Lease,
) -> Response {
    let access = lease.dispatched_access(access);
    let account = lease.account_id.unwrap();
    let provider = lease.provider.clone().unwrap();
    let cancel = state.shutdown.child_token();
    let registration = match state.profiles.register_inference(account, cancel.clone()) {
        Ok(r) => r,
        Err(e) => return crate::client_api::client_error(e),
    };
    let streaming = raw.value["stream"] == true;
    let background = raw.value["background"] == true;
    let total_timeout = raw.total_timeout(&context);
    let history_input = std::mem::take(&mut raw.history_input);
    let setup = async {
        state.check_route_loop(&provider.base_url).await?;
        state.operations.check_active_inference_route(
            lease.request_id(),
            account,
            &access,
            &provider,
            raw.value["model"].as_str().unwrap_or(""),
        )?;
        let config = state.profiles.upstream(account).await?;
        if config.provider() != provider {
            return Err(Error::new("ROUTE_CHANGED", "上游配置已改变，请重新请求。"));
        }
        let proxy = state.operations.account_proxy(account).resolved().await?;
        let client = state
            .upstream_connections
            .client(account, &provider, &proxy)
            .await?;
        let binding = Binding {
            pending_request: raw.pending_request,
            native_tools: false,
            search_options: None,
            account,
            model: raw.value["model"].as_str().unwrap_or("").into(),
            provider: provider.clone(),
            websocket: false,
        };
        let previous = raw.value["previous_response_id"]
            .as_str()
            .map(|id| bindings::lookup(&state.operations, &access, id))
            .transpose()?
            .flatten();
        let path_with_query = raw
            .query
            .as_ref()
            .map(|query| format!("{}?{query}", raw.path));
        let omit = history_input.omissions(account);
        // An already-open upstream WebSocket cannot carry a new HTTP turn
        // header. Never let a metadata-only mixed compaction become a normal
        // generation if its transport drops or ignores the metadata.
        let add_trigger = history_input.is_mixed_compaction()
            && raw.path == "responses"
            && !raw.value["input"]
                .as_array()
                .and_then(|v| v.last())
                .is_some_and(|v| v["type"] == "compaction_trigger");
        if !omit.is_empty() || add_trigger {
            // A direct wire view may abbreviate large text and inline media.
            // Decode the original before editing the outgoing payload.
            raw.body.materialize(&mut raw.value).await?;
            if let Some(items) = raw.value["input"].as_array_mut() {
                items.retain(|item| omit.keep(item));
                if add_trigger {
                    items.push(json!({"type":"compaction_trigger"}));
                }
            }
        }
        if raw.path == "responses" {
            raw.body.apply_client_effort(&mut raw.value).await?;
        }
        let body = raw.body.take();
        let transfer = transport::send(
            &config,
            &client,
            || proxy.client(),
            raw.method.clone(),
            path_with_query.as_deref().unwrap_or(&raw.path),
            total_timeout,
            &raw.headers,
            body,
            raw.value.take(),
            &binding,
            previous.as_ref(),
            &access,
            &state.upstream_connections,
            || {
                if cancel.is_cancelled() {
                    return Err(Error::new("REQUEST_CANCELLED", "请求已取消。"));
                }
                history_input.check_sources(&state.operations)?;
                state.operations.check_active_inference_route(
                    lease.request_id(),
                    account,
                    &access,
                    &provider,
                    &binding.model,
                )
            },
        )
        .await?;
        Ok::<_, Error>((transfer, binding))
    };
    // Keep the same subscription through connection, upload, response headers and body.
    // In particular, a silent upstream must not keep a paused key's lease occupied.
    let operations = state.operations.clone();
    let admitted = access.clone();
    let mut revoked = Box::pin(async move { operations.admitted_key_lost(&admitted).await });
    let (transfer, mut binding) = match tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(Error::new("REQUEST_CANCELLED", "请求已取消。")),
        error = &mut revoked => Err(error),
        result = setup => result,
    } {
        Ok(v) => v,
        Err(e) => {
            let _ = lease.complete::<()>(Err(e.clone()));
            return crate::client_api::client_error(e);
        }
    };
    binding.websocket = transfer.link.is_some();
    let protocol = if binding.websocket {
        "ws"
    } else if crate::http_media::is_event_stream(&transfer.headers) {
        "sse"
    } else {
        "http"
    };
    // Submission has already happened; diagnostics must not interrupt delivery.
    let _ =
        state
            .operations
            .record_direct_transport(context.id, protocol, "API Key 账户使用上游直连");
    let status = transfer.status;
    let mut response_headers = transfer.headers.clone();
    if let Some(id) = response_headers.get("x-request-id").cloned() {
        response_headers.insert("x-upstream-request-id", id);
    }
    let aggregate = binding.websocket && !streaming;
    if aggregate {
        response_headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    }
    let (tx, rx) = mpsc::channel::<Result<Bytes>>(16);
    // A WS terminal converted into an HTTP reply has no response headers of its own.
    let (failure, mut observed_failure) = tokio::sync::oneshot::channel::<Error>();
    let stream_cancel = cancel.clone();
    let delivery = Delivery {
        state: state.clone(),
        access,
        context,
        path: raw.path,
        method: raw.method,
        aggregate,
        background,
        failure: aggregate.then_some(failure),
        history_input,
        binding,
        transfer,
        lease,
        cancel,
        _registration: registration,
    };
    state.tasks.spawn(delivery.run(tx, revoked, total_timeout));
    let stream = futures_util::stream::unfold(
        (rx, crate::inference::CancelOnDrop(stream_cancel)),
        |(mut rx, guard)| async move { rx.recv().await.map(|v| (v, (rx, guard))) },
    );
    let body = Body::from_stream(stream);
    let mut response = if aggregate {
        match to_bytes(body, usize::MAX).await {
            Ok(bytes) => {
                let value = parse_document(&bytes).unwrap_or(Value::Null);
                let status = if value["type"] == "error" {
                    if let Ok(error) = observed_failure.try_recv()
                        && let Some(seconds) = error.retry_seconds()
                    {
                        response_headers.insert(header::RETRY_AFTER, seconds.into());
                    }
                    value["status"]
                        .as_u64()
                        .or_else(|| value["status_code"].as_u64())
                        .and_then(|n| u16::try_from(n).ok())
                        .and_then(|n| axum::http::StatusCode::from_u16(n).ok())
                        .filter(|s| s.is_client_error() || s.is_server_error())
                        .unwrap_or(axum::http::StatusCode::BAD_GATEWAY)
                } else {
                    status
                };
                (status, bytes).into_response()
            }
            Err(error) => return crate::client_api::client_error(body_error(error)),
        }
    } else {
        (status, body).into_response()
    };
    *response.headers_mut() = response_headers;
    response
}
struct Delivery {
    state: Arc<AdminState>,
    access: ClientAccess,
    context: RequestContext,
    path: String,
    method: Method,
    aggregate: bool,
    background: bool,
    failure: Option<tokio::sync::oneshot::Sender<Error>>,
    history_input: crate::responses::HistoryInput,
    binding: Binding,
    transfer: transport::Transfer,
    lease: Lease,
    cancel: tokio_util::sync::CancellationToken,
    _registration: crate::profiles::InferenceRegistration,
}

pub(crate) fn response_terminal(kind: &str) -> bool {
    matches!(
        kind,
        "response.completed"
            | "response.incomplete"
            | "response.failed"
            | "response.cancelled"
            | "error"
    )
}

pub(crate) fn json_response_event_type(response: &Value, background: bool) -> Result<&'static str> {
    if response["status"] == "failed" {
        return Ok("response.failed");
    }
    if response["error"].is_object() {
        return Ok("error");
    }
    match response["status"].as_str() {
        Some("completed") => Ok("response.completed"),
        Some("incomplete") => Ok("response.incomplete"),
        Some("queued") if background => Ok("response.queued"),
        Some("in_progress") if background => Ok("response.in_progress"),
        Some("queued" | "in_progress") => Err(Error::new(
            "UPSTREAM_INVALID_RESPONSE",
            "上游只返回了进行中状态，前台请求已结束且没有后续事件。中转站未重发请求。",
        )),
        Some("cancelled") => Err(Error::new("REQUEST_CANCELLED", "上游响应已取消。")),
        _ => Err(Error::new(
            "UPSTREAM_INVALID_RESPONSE",
            "上游未返回有效的 Responses 对象。",
        )),
    }
}

// Keep only enough information to close a started HTTP event stream on
// transport failure. Never turn a partial tool call into completed output.
#[derive(Default)]
struct StartedStream {
    id: Option<String>,
    sequence: u64,
}

impl StartedStream {
    fn observe(&mut self, event: &Value) {
        self.sequence = event["sequence_number"]
            .as_u64()
            .unwrap_or(self.sequence)
            .saturating_add(1);
        if self.id.is_none()
            && matches!(
                event["type"].as_str(),
                Some("response.created" | "response.in_progress" | "response.queued")
            )
        {
            self.id = event["response"]["id"]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 512)
                .map(str::to_owned);
        }
    }

    fn failure(&self, error: &Error) -> Option<Bytes> {
        let id = self.id.as_ref()?;
        let message = match error.code.as_str() {
            "UPSTREAM_TIMEOUT" => error.message.as_str(),
            "UPSTREAM_CONNECTION_FAILED" => "上游响应连接中断，中转站未重发请求。",
            "UPSTREAM_INVALID_RESPONSE" => "上游事件流缺少有效终态，中转站未重发请求。",
            _ => return None,
        };
        let event = json!({"type":"response.failed","sequence_number":self.sequence,
            "response":{"object":"response","id":id,"status":"failed","output":[],"usage":null,
            "error":{"code":error.code,"message":message}}});
        Some(Bytes::from(format!(
            "event: response.failed\ndata: {event}\n\n"
        )))
    }
}

impl Delivery {
    async fn run(
        mut self,
        tx: mpsc::Sender<Result<Bytes>>,
        mut revoked: futures_util::future::BoxFuture<'static, Error>,
        total_timeout: Option<Duration>,
    ) {
        let status = self.transfer.status;
        let scope = super::QuotaScope::from_headers(&self.transfer.headers);
        let sse = self
            .transfer
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| crate::http_media::is_type(v, "text/event-stream"));
        let aggregate = self.aggregate;
        let responses = self.path == "responses" || self.path.starts_with("responses/");
        let access_only = self.method != Method::POST;
        let direct_stream = sse
            && !aggregate
            && self.path == "responses"
            && !access_only
            && !self.context.websocket
            && status.is_success()
            && !self.background;
        let mut started = StartedStream::default();
        let mut parser = if responses {
            Events::responses()
        } else {
            Events::default()
        };
        let mut document = Vec::new();
        let mut last = Value::Null;
        let mut first = None;
        let mut terminal = false;
        let mut complete = false;
        let mut event_error = None;
        let mut notice = None;
        // Leave a short window for HTTP trailers without holding a model
        // lease for another full idle interval after a confirmed terminal.
        let mut trailers = None;
        let deadline = total_timeout.map(|limit| tokio::time::Instant::now() + limit);
        let result:Result<()>=async {
            loop {
                let chunk=tokio::select! {
                    biased;
                    _=self.cancel.cancelled()=>return Err(Error::new("REQUEST_CANCELLED","请求已取消。")),
                    _=async { tokio::time::sleep_until(deadline.unwrap()).await }, if deadline.is_some()=>Some(Err(Error::new("UPSTREAM_TIMEOUT","上游请求超过 30 分钟。"))),
                    _=async { tokio::time::sleep_until(trailers.unwrap()).await }, if trailers.is_some()=> {
                        notice.get_or_insert_with(trailer_error);
                        break;
                    }
                    _=tokio::time::sleep_until(self.transfer.progress.deadline)=>Some(Err(self.transfer.progress.timeout())),
                    _=tx.closed()=>return Err(Error::new("STREAM_CONSUMER_CLOSED","客户端已断开。")),
                    error=&mut revoked=>return Err(error),
                    chunk=self.transfer.chunks.next()=>chunk,
                };
                let Some(chunk)=chunk else {break;};
                let chunk = match chunk {
                    Ok(chunk) => chunk,
                    Err(_) if terminal && status.is_success() => {
                        notice.get_or_insert_with(trailer_error);
                        break;
                    }
                    Err(error) => return Err(error),
                };
                if sse {
                    for mut value in parser.push(&chunk)? {
                        let kind=value["type"].as_str().unwrap_or("");
                        if terminal {
                            if response_terminal(kind) {
                                notice.get_or_insert_with(trailer_error);
                            }
                            continue;
                        }
                        self.transfer.progress.event(&value);
                        if direct_stream {started.observe(&value);}
                        if first.is_none() && kind.ends_with(".delta") {first=Some(crate::now_ms());}
                        if matches!(kind,"response.failed"|"error") {event_error=Some(scope.response_error(status,&value));}
                        if kind=="response.incomplete" {event_error=Some(Error::new("UPSTREAM_INCOMPLETE","上游响应未完成。"));}
                        if kind=="response.cancelled" {event_error=Some(Error::new("REQUEST_CANCELLED","上游响应已取消。"));}
                        let accepted = kind == "response.completed"
                            || (kind == "response.incomplete" && !self.history_input.is_mixed_compaction());
                        if response_terminal(kind) || (!responses && matches!(kind,"image_generation.completed"|"image_edit.completed")) {
                            // Capture the model result before any fallible local work.
                            terminal=true;
                            if responses && !self.context.websocket {
                                trailers = Some(tokio::time::Instant::now() + Duration::from_secs(5));
                            }
                            let has_response = value["response"].is_object();
                            last=if has_response {value["response"].take()}else{value};
                            if !access_only && has_response && status.is_success() {
                                self.remember(&last,accepted,&mut notice).await?;
                            }
                            if self.context.websocket {break;}
                        } else if !access_only && value["response"].is_object() && status.is_success() {
                            self.remember(&value["response"],false,&mut notice).await?;
                        }
                    }
                } else {
                    if !responses && document.len()+chunk.len()>64*1024*1024 {return Err(Error::new("PAYLOAD_TOO_LARGE","上游响应超过 64 MiB。"));}
                    self.transfer.progress.data(&chunk);
                    document.extend_from_slice(&chunk);
                }
                if !aggregate {send(&tx,Ok(chunk)).await?;}
                if parser.ended() || (terminal && self.context.websocket) {break;}
            }
            if !sse {
                last=match parse_document(&document) {
                    Ok(value)=>value,
                    Err(_) if status.is_success() && self.method!=Method::DELETE=>{
                        // HTTP has already forwarded the original body. Record the
                        // protocol failure without replacing it or replaying work.
                        complete=true;
                        return Err(Error::new("UPSTREAM_INVALID_RESPONSE","上游未返回有效 JSON。"));
                    },
                    Err(_)=>Value::Null,
                };
                if status.is_success() && self.method==Method::POST && self.path=="responses" {
                    if let Err(error)=json_response_event_type(&last, self.background) {
                        complete=true;
                        return Err(error);
                    }
                }
                if status.is_success() && self.method==Method::POST {
                    if self.path == "responses" && matches!(last["status"].as_str(),Some("queued"|"in_progress")) && last["error"].is_null() {
                        self.binding.pending_request = Some(self.context.id);
                    }
                    let accepted=matches!(last["status"].as_str(),Some("completed"|"incomplete")) || (last["object"]=="response.compaction" && last["error"].is_null());
                    terminal = accepted;
                    self.remember(&last,accepted,&mut notice).await?;
                }
                if last["status"]=="failed" || last["error"].is_object() {event_error=Some(scope.response_error(status,&last));}
                if last["status"]=="incomplete" {event_error=Some(Error::new("UPSTREAM_INCOMPLETE","上游响应未完成。"));}
            }
            if status.is_success() && self.method==Method::DELETE {
                bindings::delete(&self.state.operations,&self.access,self.path.trim_start_matches("responses/"))?;
            }
            if aggregate {
                if let (Some(failure),Some(error))=(self.failure.take(),&event_error) {
                    let _=failure.send(error.clone());
                }
                send(&tx,Ok(serde_json::to_vec(&last)?.into())).await?;
            }
            complete=!status.is_success() || !sse || terminal;
            if !status.is_success(){return Err(scope.response_error(status,&last));}
            if sse && !terminal{return Err(Error::new("UPSTREAM_INVALID_RESPONSE","上游流未返回终态。"));}
            if access_only {
                // A standalone error envelope reports a failed lookup. A stored
                // response.failed event instead describes the original generation.
                if last["type"] == "error" || (last["status"].is_null() && last["error"].is_object()) {
                    return Err(scope.response_error(status, &last));
                }
                if self.method == Method::GET && self.binding.pending_request.is_some() {
                    bindings::reconcile_background(&self.state.operations, &self.access,
                        self.path.trim_start_matches("responses/"), &self.binding, &last)?;
                }
                // The retrieved object's historical error is not an error of the lookup.
                return Ok(());
            }
            if let Some(error)=&event_error{return Err(error.clone());}
            Ok(())
        }.await;
        if let Err(error) = &result {
            if !complete {
                // Do not append events after [DONE], or accidentally seal a
                // truncated upstream frame by inserting a blank line.
                let failure =
                    if direct_stream && !terminal && !parser.ended() && parser.frames.at_boundary()
                    {
                        started.failure(error)
                    } else {
                        None
                    };
                let _ = send(&tx, failure.ok_or_else(|| error.clone())).await;
            }
        }
        if access_only {
            self.lease.retry_after = self
                .transfer
                .retry_after
                .or_else(|| result.as_ref().err()?.retry_after);
            let _ = self.lease.finish_response_access(result);
            let _ = self
                .state
                .operations
                .record_delivery(self.context.id, !tx.is_closed());
            return;
        }
        let mut summary = super::summary(&last, first);
        if self.binding.pending_request.is_some()
            && result.is_ok()
            && let Some(status @ ("queued" | "in_progress")) = last["status"].as_str()
        {
            summary.outcome = status.to_owned();
            summary.usage = None;
        }
        summary.model_started_at = self.transfer.model_started_at;
        // A later delivery failure cannot overwrite an observed model terminal.
        let model_error = if terminal && status.is_success() {
            event_error.as_ref()
        } else {
            result.as_ref().err()
        };
        let response_error = if terminal && status.is_success() && model_error.is_none() {
            result.as_ref().err()
        } else {
            None
        };
        if let Some(error) = model_error {
            summary.outcome = if crate::execution::cancelled(&error.code) {
                "cancelled"
            } else {
                "failed"
            }
            .into();
            summary.error_code = Some(error.code.clone());
            summary.error_message = Some(error.message.clone());
        }
        let outcome = ExecutionOutcome {
            model: Ok(summary),
            cleanup_error: None,
        };
        self.lease.retry_after = self
            .transfer
            .retry_after
            .or_else(|| model_error?.retry_after);
        let _ = self
            .lease
            .finish_observed(&outcome, response_error, notice.as_ref(), None);
        let _ = self
            .state
            .operations
            .record_delivery(self.context.id, !tx.is_closed());
    }
    async fn remember(
        &mut self,
        response: &Value,
        accepted: bool,
        notice: &mut Option<Error>,
    ) -> Result<()> {
        let _slot = if accepted {
            self.state
                .responses
                .publication_slot(self.history_input.len())
                .await
        } else {
            None
        };
        if self.path == "responses"
            && let Some(id) = response["id"].as_str()
        {
            match self.state.upstream_connections.remember(
                &self.state.operations,
                &self.access,
                id,
                &self.binding,
                self.transfer.link.as_ref(),
            ) {
                Ok(()) => {}
                // Keep an existing owner intact and never publish a socket for an
                // unsaved id. The current caller still owns this generation.
                Err(e)
                    if matches!(
                        e.code.as_str(),
                        "RESPONSE_STORAGE"
                            | "RESPONSE_STORAGE_FULL"
                            | "RESPONSE_CHAIN_MISMATCH"
                            | "RESPONSE_ID_UNSUPPORTED"
                    ) =>
                {
                    notice.get_or_insert(e);
                }
                Err(e) => return Err(e),
            }
        }
        // Intermediate/failed events cannot publish a replacement history.
        if !accepted && self.history_input.is_replay() {
            return Ok(());
        }
        let outcome = crate::responses::remember_upstream_output(
            &self.state.responses,
            &self.access,
            self.binding.account,
            &self.binding.model,
            &self.binding.provider,
            if accepted {
                std::mem::take(&mut self.history_input)
            } else {
                Default::default()
            },
            response,
        );
        match outcome {
            Err(e)
                if matches!(
                    e.code.as_str(),
                    "RESPONSE_STORAGE" | "RESPONSE_STORAGE_FULL"
                ) =>
            {
                // Access, route and encrypted-history conflicts must remain fatal.
                self.state.operations.check_active_inference_route(
                    self.lease.request_id(),
                    self.binding.account,
                    &self.access,
                    &self.binding.provider,
                    &self.binding.model,
                )?;
                notice.get_or_insert(e);
                Ok(())
            }
            other => other,
        }
    }
}

fn trailer_error() -> Error {
    Error::new("UPSTREAM_TRAILER_ERROR", "上游已返回终态，后续数据流异常。")
}

pub(crate) async fn send(tx: &mpsc::Sender<Result<Bytes>>, value: Result<Bytes>) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), tx.send(value))
        .await
        .map_err(|_| Error::new("STREAM_BACKPRESSURE", "客户端读取超时。"))?
        .map_err(|_| Error::new("STREAM_CONSUMER_CLOSED", "客户端已断开。"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_responses_generation_uses_idle_deadlines_alone() {
        let context = RequestContext::default();
        let mut raw = Raw::json("responses", json!({"input":"x"})).unwrap();
        assert_eq!(raw.total_timeout(&context), None);
        let fixed = Some(Duration::from_secs(1800));
        raw.value["generate"] = json!(false);
        assert_eq!(raw.total_timeout(&context), fixed);
        raw.value = json!({"input":[{"type":"compaction_trigger"}]});
        assert_eq!(raw.total_timeout(&context), fixed);
        for path in ["responses/compact", "images/generations", "alpha/search"] {
            let raw = Raw::json(path, json!({})).unwrap();
            assert_eq!(raw.total_timeout(&context), fixed);
        }
        raw.method = Method::GET;
        raw.path = "responses/resp_1".into();
        assert_eq!(raw.total_timeout(&context), fixed);
    }

    #[test]
    fn event_observer_handles_bom_cr_and_split_crlf_without_dispatching_partial_frames() {
        let events = [
            json!({"type":"response.output_text.delta","delta":"中文🌍"}),
            json!({"type":"response.completed","response":{"id":"r","status":"completed"}}),
        ];
        for newline in ["\n", "\r", "\r\n"] {
            let wire = format!(
                "\u{feff}{}",
                events
                    .iter()
                    .map(|event| format!("data: {event}{newline}{newline}"))
                    .collect::<String>()
            );
            for cut in 0..=wire.len() {
                let mut parser = Events::default();
                let mut actual = parser.push(&wire.as_bytes()[..cut]).unwrap();
                actual.extend(parser.push(&wire.as_bytes()[cut..]).unwrap());
                assert_eq!(actual, events, "newline={newline:?}, cut={cut}");
            }
        }
        assert!(
            Events::default()
                .push(b"data: {\"type\":\"response.completed\"}\n")
                .unwrap()
                .is_empty()
        );
    }

    fn configure_preview_routes(
        ops: &crate::operations::Operations,
    ) -> (uuid::Uuid, crate::provider::Provider) {
        let direct = uuid::Uuid::new_v4();
        let native = uuid::Uuid::new_v4();
        ops.register_accounts(&[(direct, "direct".into()), (native, "native".into())])
            .unwrap();
        let p: crate::provider::Provider = serde_json::from_value(serde_json::json!({
            "id":"test","model":"model","baseUrl":"http://127.0.0.1:9/v1","auth":"none",
            "forwardHeaders":[],"requiredHeaders":[],"mcpServers":[]
        }))
        .unwrap();
        let mut api = p.clone();
        api.execution = crate::provider::Execution::ApiKey;
        ops.set_inference_route(direct, ops.settings_revision(), Some(api))
            .unwrap();
        (native, p)
    }

    #[test]
    fn direct_only_admission_skips_native_input_copy_but_mixed_groups_keep_matching() {
        use crate::operations::{DEFAULT_GROUP, Operations};
        let root = tempfile::tempdir().unwrap();
        let ops = Operations::open(root.path()).unwrap();
        let (native, p) = configure_preview_routes(&ops);
        let body = serde_json::json!({"model":"model","input":"x".repeat(1024*1024)});
        assert!(super::native_preview(&ops, DEFAULT_GROUP, &body).is_none());
        ops.set_inference_route(native, ops.settings_revision(), Some(p))
            .unwrap();
        assert!(super::native_preview(&ops, DEFAULT_GROUP, &body).is_some());
        assert!(super::native_preview(&ops, uuid::Uuid::new_v4(), &body).is_none());
        let body = json!({"model":"model","input":[
            {"type":"configuration_update","reasoning":{"effort":"none"}},
            {"role":"user","content":"hi"}
        ]});
        let preview = super::native_preview(&ops, DEFAULT_GROUP, &body).unwrap();
        assert_eq!(preview.input[0]["reasoning"]["effort"], "low");
        assert_eq!(body["input"][0]["reasoning"]["effort"], "none");
    }

    // Run each path in its own test process to compare peak resident memory.
    fn measure_preview(mixed: bool) {
        use crate::operations::{DEFAULT_GROUP, Operations};
        let root = tempfile::tempdir().unwrap();
        let ops = Operations::open(root.path()).unwrap();
        let (native, provider) = configure_preview_routes(&ops);
        if mixed {
            ops.set_inference_route(native, ops.settings_revision(), Some(provider))
                .unwrap();
        }
        for mib in [1, 16, 64] {
            // Supply the native defaults explicitly so both paths measure
            // and charge the same serialized size.
            let mut body =
                serde_json::json!({"model":"model","input":"","tools":[],"tool_choice":"auto"});
            let expected = crate::media::json_size(&body).unwrap() + mib * 1024 * 1024;
            body["input"] = serde_json::Value::String("x".repeat(mib * 1024 * 1024));
            let start = std::time::Instant::now();
            let request = super::native_preview(&ops, DEFAULT_GROUP, &body);
            let bytes = match &request {
                Some(preview) => preview.body_bytes,
                None => crate::media::json_size(&body).unwrap(),
            };
            let elapsed = start.elapsed();
            assert_eq!(request.is_some(), mixed);
            assert_eq!(bytes, expected);
            eprintln!("mixed={mixed} input={mib}MiB bytes={bytes} preparation={elapsed:?}");
            std::hint::black_box((&body, &request));
        }
    }

    #[test]
    #[ignore = "synthetic direct-only request preparation with up to 64 MiB of input"]
    fn measure_direct_preview() {
        measure_preview(false);
    }

    #[test]
    #[ignore = "synthetic control with the same input and native continuation matching enabled"]
    fn measure_mixed_preview() {
        measure_preview(true);
    }
}

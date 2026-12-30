//! HTTP Responses adapter. Explicit compaction uses account-authenticated HTTP.
pub(crate) mod affinity;
mod body;
mod body_limit;
pub(crate) use body_limit::{RequestLimit, RequestMemory, available_memory};
mod client_actions;
mod compaction;
mod compatibility;
pub(crate) mod continuation;
mod control;
pub(crate) use control::SteerCommand;
pub(crate) mod diagnostics;
mod events;
mod execute;
mod guardian;
mod tool_policy;
pub use execute::run;
pub(crate) use execute::{run_profiled, run_with_history};
mod rebuild;
pub(crate) use rebuild::RebuildPrefix;
mod replay;
pub(crate) use replay::{HistoryInput, ReplayOrigin};
mod request;
pub(crate) use request::tool_output;
pub(crate) mod reuse;
#[cfg(test)]
mod routing_tests;
mod search;
mod service_tier;
mod sse;
pub(crate) use service_tier::{verify_audio, verify_model};
mod storage;
mod tool_arguments;
mod tool_catalog;
pub(crate) mod video;
pub mod websocket;
use crate::{
    admin::AdminState,
    error::{Error, Result},
    inference::{CancelOnDrop, RequestJob},
    operations::ClientAccess,
    provider::Provider,
    rpc::Rpc,
};
use axum::{
    Json,
    extract::{Extension, Path, State},
    response::{IntoResponse, Response},
};
pub(crate) use body::{JsonBody, decode_bounded as decode_body, read_body};
pub use request::Request;
pub(crate) use request::{
    PredictionOrigin, PredictionParent, effort_id, standard_effort, valid_effort,
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
pub use storage::Store;

pub(crate) const DEFAULT_EFFORT: &str = "low";

pub(crate) fn none_effort_update(item: &Value) -> bool {
    item["type"] == "configuration_update" && item["reasoning"]["effort"] == "none"
}

pub(crate) fn normalize_effort_updates(input: &mut [Value]) {
    for item in input.iter_mut().filter(|item| none_effort_update(item)) {
        item["reasoning"]["effort"] = json!(DEFAULT_EFFORT);
    }
}

/// Resolve caller settings before deciding whether a direct payload needs a default.
pub(crate) fn admission_reasoning_effort(
    store: &Store,
    access: &ClientAccess,
    value: &Value,
) -> (Option<String>, Option<String>) {
    let input = value["input"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let all_turns = value["reasoning"]["context"] == "all_turns";
    // Usually the latest control item is in this request; avoid copying the
    // full conversation merely to read one setting. A direct upstream chain
    // need not have a local continuation, in which case only its wire input is known.
    let previous = if (all_turns || value["reasoning"]["effort"].is_null())
        && !input
            .iter()
            .any(|item| item["type"] == "configuration_update")
    {
        value["previous_response_id"]
            .as_str()
            .and_then(|id| store.cached(access, id).ok())
    } else {
        None
    };
    let history = previous
        .as_ref()
        .and_then(|previous| previous.last_configuration())
        .map_or(input, std::slice::from_ref);
    let effort = request::effective_effort(&value["reasoning"], history, all_turns);
    let supplied = effort_id(effort).map(|id| id.into_owned());
    if effort.is_null() || effort == "none" {
        (Some(DEFAULT_EFFORT.into()), supplied)
    } else {
        (supplied, None)
    }
}
// Only canonical, bounded Codex turn metadata can declare a metadata-only
// compaction. Conflicting markers, warmups and stateful requests stay strict.
pub(crate) fn metadata_compaction(value: &Value, headers: affinity::identity::Headers) -> bool {
    let metadata = &value["client_metadata"]["x-codex-turn-metadata"];
    if headers.compaction == Some(false)
        || (metadata.is_null() && headers.compaction != Some(true))
        || !replay::standalone(value)
        || !value["input"]
            .as_array()
            .is_some_and(|items| !items.is_empty())
    {
        return false;
    }
    metadata.is_null() || compaction_turn(value).is_some()
}

// Local summarization uses the same request_kind as remote compaction, but
// expects an assistant message. Only the explicit control item or dedicated
// endpoint can override that choice. Older markers omit the implementation.
fn remote_compaction_marker(turn: &Value) -> bool {
    turn["request_kind"] == "compaction" && turn["compaction"]["implementation"] != "responses"
}

pub(crate) fn compaction_turn(value: &Value) -> Option<Value> {
    value["client_metadata"]["x-codex-turn-metadata"]
        .as_str()
        .filter(|raw| raw.len() <= 16 * 1024)
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .filter(remote_compaction_marker)
}

pub(crate) fn route_account(
    store: &Store,
    ops: &crate::operations::Operations,
    access: &ClientAccess,
    value: &Value,
    keys: Vec<String>,
    compaction: bool,
) -> Result<(Option<uuid::Uuid>, HistoryInput)> {
    if let Some(id) = value["previous_response_id"].as_str() {
        let account = verify_binding(ops, store.binding(access, id)?)?;
        return Ok((account, HistoryInput::new(keys, None)));
    }
    let history = value["input"].as_array().map_or(&[][..], Vec::as_slice);
    let (binding, replay) = replay::Routing {
        store,
        ops,
        access,
        model: value["model"].as_str().unwrap_or(""),
        history,
        keys: &keys,
    }
    .resolve(replay::Mode::from_options(value, compaction), None, None)?;
    let account = verify_binding(ops, binding)?;
    Ok((account, HistoryInput::new(keys, replay)))
}

pub(crate) fn history_account(
    store: &Store,
    ops: &crate::operations::Operations,
    access: &ClientAccess,
    value: &Value,
    keys: &[String],
) -> Result<Option<uuid::Uuid>> {
    let binding = store.binding_for_keys(access, value["model"].as_str().unwrap_or(""), keys)?;
    verify_binding(ops, binding)
}

fn verify_binding(
    ops: &crate::operations::Operations,
    binding: Option<storage::Binding>,
) -> Result<Option<uuid::Uuid>> {
    if let Some(binding) = &binding {
        if ops
            .configured_provider(binding.account)
            .as_ref()
            .map(reuse::provider_digest)
            .transpose()?
            != Some(binding.provider)
        {
            return Err(Error::new(
                "RESPONSE_CHAIN_MISMATCH",
                "原响应上游配置已改变，请开始新会话。",
            ));
        }
    }
    Ok(binding.map(|b| b.account))
}
pub(crate) fn remember_upstream_output(
    store: &Store,
    access: &ClientAccess,
    account: uuid::Uuid,
    model: &str,
    provider: &Provider,
    input: HistoryInput,
    response: &Value,
) -> Result<()> {
    store.remember_output(
        access,
        input,
        response,
        &storage::Binding {
            account,
            model: model.into(),
            provider: reuse::provider_digest(provider)?,
        },
    )
}

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub(crate) fn invalid(message: &str) -> Error {
    Error::new("INVALID_INPUT", message)
}

/// Standalone tools use the same duplicate-key checks as hosted tool events.
pub(crate) fn native_tool_arguments(raw: &str) -> Option<Value> {
    tool_arguments::parse(raw).ok().filter(Value::is_object)
}

pub(crate) fn native_compaction_requires_transport() -> Error {
    Error::new(
        "INVALID_INPUT",
        "显式压缩必须通过原生账户认证的 HTTP 传输执行。",
    )
}

/// Request-local sizes only. Slot offers and the final reservation use the same
/// immutable input, but the selected backend and its location may change.
pub(crate) struct ReservationPlan<'a> {
    pub(crate) matcher: reuse::Matcher<'a>,
    request: &'a Request,
    history: &'a [Value],
    initial: Option<usize>,
    sessions: std::collections::HashMap<reuse::Session, usize>,
}

impl<'a> ReservationPlan<'a> {
    pub(crate) fn new(
        access: &'a ClientAccess,
        request: &'a Request,
        history: &'a [Value],
    ) -> Self {
        Self {
            matcher: reuse::Matcher::new(access, request, history),
            request,
            history,
            initial: None,
            sessions: Default::default(),
        }
    }

    pub(crate) fn bytes(
        &mut self,
        rpc: Option<&Rpc>,
        session: Option<&reuse::Session>,
    ) -> Result<usize> {
        let cached = match session {
            Some(session) => self.sessions.get(session).copied(),
            None => self.initial,
        };
        let mut bytes = if let Some(size) = cached {
            size
        } else {
            let size = self.base_bytes(session)?;
            if let Some(session) = session {
                self.sessions.insert(session.clone(), size);
            } else {
                self.initial = Some(size);
            }
            size
        };
        // Only new turns inject search declarations. A tool continuation may
        // also queue messages, already counted in base_bytes.
        if session.is_none_or(|s| s.calls.is_empty())
            && let Some(item) = rpc.and_then(|r| {
                r.location_search_item(&self.request.tools, self.request.tool_choice == "none")
            })
        {
            bytes = bytes.saturating_add(crate::media::json_size(&item)?);
        }
        Ok(bytes)
    }

    fn base_bytes(&mut self, session: Option<&reuse::Session>) -> Result<usize> {
        let request = self.request;
        let offset = session
            .map(|s| self.matcher.continuation(s))
            .transpose()?
            .flatten();
        if let Some(session) = session.filter(|s| !s.calls.is_empty()) {
            let batch = offset
                .and_then(|offset| continuation::replies(request, session, self.history, offset))
                .ok_or_else(|| invalid("工具结果与待答线程不匹配。"))?;
            return batch
                .answers
                .iter()
                .map(|(_, value)| value)
                .chain(batch.trailing.iter().map(|item| item.as_ref()))
                .try_fold(0usize, |sum, value| {
                    Ok(sum.saturating_add(crate::media::json_size(value)?))
                });
        }
        let items = request.native_input(self.history, offset);
        let initial = if session.is_none() {
            crate::media::json_size(&request.dynamic_tools())?
                + request.instructions.as_ref().map_or(0, String::len)
        } else {
            0
        };
        items.iter().try_fold(initial, |sum, item| {
            Ok(sum.saturating_add(crate::media::json_size(item)?))
        })
    }
}

fn apply_http_settings(
    state: &AdminState,
    access: &ClientAccess,
    context: &mut crate::execution::RequestContext,
    value: &mut Value,
) -> Result<()> {
    // A mixed group already resolved the model in upstream::dispatch.
    if context.admission.is_none() {
        if let Some(limit) = &context.body_limit {
            state.files.resolve(access, value, limit)?;
        }
        context.original_model = state.operations.apply_model_mapping(access, value)?;
        access.apply_fast_mode(value);
    }
    Ok(())
}

pub async fn create(
    State(state): State<Arc<AdminState>>,
    Extension(access): Extension<ClientAccess>,
    Extension(mut context): Extension<crate::execution::RequestContext>,
    body::JsonBody(mut value): body::JsonBody,
) -> Response {
    if let Err(error) = apply_http_settings(&state, &access, &mut context, &mut value) {
        return crate::client_api::client_error(error);
    }
    let request = match Request::parse_with_headers(value, context.identity_headers) {
        Ok(r) => r,
        Err(e) => return crate::client_api::client_error(e),
    };
    respond(state, access, request, context).await
}
pub async fn compact(
    State(state): State<Arc<AdminState>>,
    Extension(access): Extension<ClientAccess>,
    Extension(mut context): Extension<crate::execution::RequestContext>,
    body::JsonBody(mut value): body::JsonBody,
) -> Response {
    let original = crate::operations::request_content::request_snapshot(&value);
    if let Err(error) = apply_http_settings(&state, &access, &mut context, &mut value) {
        return crate::client_api::client_error(error);
    }
    value["stream"] = json!(false);
    value["store"] = json!(false);
    let compaction_body = request::compaction_options(&value);
    let mut request = match Request::parse(value) {
        Ok(request) => request,
        Err(error) => return crate::client_api::client_error(error),
    };
    request.original = Arc::new(original);
    request.compact = true;
    request.compact_endpoint = true;
    request.compaction_body = Some(compaction_body);
    respond(state, access, request, context).await
}
async fn respond(
    state: Arc<AdminState>,
    access: ClientAccess,
    request: Request,
    context: crate::execution::RequestContext,
) -> Response {
    let stream = request.stream;
    // Keep the monotonic deadline out of event JSON until the HTTP response is built.
    let (advice, mut retry) = tokio::sync::oneshot::channel();
    let result = start(
        state,
        access,
        request,
        context,
        None,
        (!stream).then_some(advice),
    )
    .await;
    let (mut rx, guard, id) = match result {
        Ok(v) => v,
        Err(e) => return crate::client_api::client_error(e),
    };
    let mut response = if stream {
        sse::response(rx, guard)
    } else {
        let mut terminal = None;
        while let Some(mut v) = rx.recv().await {
            match v["type"].as_str() {
                Some("response.completed" | "response.failed" | "response.incomplete") => {
                    terminal = Some(Json(v["response"].take()).into_response());
                    break;
                }
                Some("error") => {
                    let mut error = Error::new(
                        v["code"].as_str().unwrap_or("UPSTREAM_INVALID_RESPONSE"),
                        v["message"].as_str().unwrap_or("原生响应失败。"),
                    );
                    error.retry_after = retry.try_recv().ok();
                    terminal = Some(crate::client_api::client_error(error));
                    break;
                }
                _ => {}
            }
        }
        drop(guard);
        terminal.unwrap_or_else(|| crate::client_api::client_error(missing_terminal()))
    };
    response
        .headers_mut()
        .insert("x-request-id", id.parse().unwrap());
    response
        .headers_mut()
        .insert("cache-control", "no-store".parse().unwrap());
    response
        .headers_mut()
        .insert("x-accel-buffering", "no".parse().unwrap());
    response
}

fn missing_terminal() -> Error {
    Error::new(
        "UPSTREAM_INVALID_RESPONSE",
        "原生响应流已结束，但未收到结束事件。中转站未自动重发请求。",
    )
}

async fn start(
    state: Arc<AdminState>,
    access: ClientAccess,
    request: Request,
    context: crate::execution::RequestContext,
    cache: Option<Arc<Store>>,
    advice: Option<tokio::sync::oneshot::Sender<codex_http_client::RetryAfter>>,
) -> Result<(mpsc::Receiver<Value>, CancelOnDrop, String)> {
    let original = request.original.clone();
    let id = context.id;
    let websocket = cache.is_some();
    let result = start_inner(state.clone(), access, request, context, cache, advice).await;
    if let Err(error) = &result {
        let (status, body) = crate::client_api::client_error_payload(error);
        let mut body = if websocket {
            websocket::error_event(error.clone())
        } else {
            body
        };
        if websocket && let Some(lane) = original["body"]["stream_id"].as_str() {
            body["stream_id"] = json!(lane);
        }
        let _ = state.operations.record_failure_content(
            id,
            Some(&original),
            &body,
            if websocket { "websocket" } else { "http" },
            if websocket {
                None
            } else {
                Some(status.as_u16())
            },
        );
    }
    result
}

fn failure_event(
    terminal: Option<Value>,
    error: &Error,
    request_id: uuid::Uuid,
    sequence: u64,
) -> Value {
    // Some clients display only the message from response.failed, without headers.
    let message = if error.code.starts_with("UPSTREAM_") {
        format!("{}（请求 ID {request_id}）", error.message)
    } else {
        error.message.clone()
    };
    if let Some(mut event) = terminal {
        event["type"] = json!("response.failed");
        event["response"]["status"] = json!("failed");
        event["response"]["error"] =
            json!({"code":crate::client_api::response_error_code(&error.code),"message":message});
        event
    } else {
        json!({"type":"error","sequence_number":sequence,"code":error.code,"message":message,"param":null,"request_id":request_id})
    }
}

async fn start_inner(
    state: Arc<AdminState>,
    access: ClientAccess,
    mut request: Request,
    context: crate::execution::RequestContext,
    cache: Option<Arc<Store>>,
    advice: Option<tokio::sync::oneshot::Sender<codex_http_client::RetryAfter>>,
) -> Result<(mpsc::Receiver<Value>, CancelOnDrop, String)> {
    request.request_id = Some(context.id);
    // HTTP may carry the review label only in headers. WS has already applied
    // per-frame precedence. Neither source grants privileges to a native turn.
    if request.subagent_kind.is_none() && context.subagent_kind.as_deref() == Some("guardian") {
        request.subagent_kind = context.subagent_kind.clone();
    }
    request.official_identity = Some(
        request
            .identity
            .resolve_for_transport(context.identity_headers, cache.is_some()),
    );
    if let Some(connection) = &cache {
        request.official_connection = Arc::downgrade(connection);
    }
    if crate::native_cache::enabled() {
        affinity::apply(&mut request, context.identity_headers);
        request.native_observation = context.native_observation.clone();
    }
    if !access.allows(&request.model) {
        return Err(Error::new("MODEL_NOT_ALLOWED", "此密钥未授权该模型。"));
    }
    let previous = match &request.previous {
        Some(id) => Some(
            match cache.as_ref().map(|cache| cache.continuation(&access, id)) {
                Some(Ok(previous)) => previous,
                _ => state.responses.continuation(&access, id)?,
            },
        ),
        None => None,
    };
    let binding = previous.as_ref().and_then(|p| p.binding.clone());
    if binding.as_ref().is_some_and(|b| b.model != request.model) {
        return Err(Error::new(
            "RESPONSE_CHAIN_MISMATCH",
            "更换模型需省略 previous_response_id 并提交完整历史。",
        ));
    }
    let mut history = previous.map(|p| p.history).unwrap_or_default();
    // The combined history is passed explicitly throughout native execution.
    history.append(&mut request.input);
    let keys = Store::routing_keys(&history);
    request::resolve_local_ids(&mut history)?;
    request::validate_history(&history)?;
    let supplied = request::effective_effort(
        &request.reasoning,
        &history,
        request.reasoning_context_all_turns,
    );
    let original_reasoning_effort = supplied
        .as_str()
        .filter(|_| supplied == "none")
        .map(str::to_owned);
    request.resolve_client_history(&mut history)?;
    // A connection-local ID supplies an actual transcript and a required
    // source. It never permits cross-account checkpoint merging.
    let mode = if request.compact {
        request
            .compaction_body
            .as_ref()
            .map_or(replay::Mode::Locked, |v| {
                replay::Mode::from_options(v, true)
            })
    } else if request.replayable {
        replay::Mode::Turn
    } else {
        replay::Mode::Locked
    };
    let (binding, replay) = replay::Routing {
        store: &state.responses,
        ops: &state.operations,
        access: &access,
        model: &request.model,
        history: &history,
        keys: &keys,
    }
    .resolve(mode, binding, context.admission.as_deref())?;
    if request.compact {
        request.parameter_handling = vec![
            json!({"path":"*","action":"adapted","reason":"客户端压缩使用账户认证提交一次请求。B 方案的流式压缩可在完整历史匹配时沿用上游 WebSocket，其余使用 HTTP。保留模型参数、工具定义和已识别的压缩选项，按密钥、分组、账户路由和模型隔离会话标识，不透传 metadata 或客户端自定义标签。"}),
        ];
    } else if request.guardian_contract().is_some()
        && let Some(note) = request
            .parameter_handling
            .iter_mut()
            .find(|n| n["path"] == "text.format.strict")
    {
        note["action"] = json!("adapted");
        note["reason"] =
            json!("Guardian 可选字段在原生 RPC 中用可空字段表示，交付前按原始审批格式校验。");
    }
    let history_bytes = crate::media::json_size(&history)?;
    state
        .profiles
        .check_continuation_busy(&access, &request, &history)?;
    let lease = if let Some(lease) = context.take_admission() {
        lease
    } else {
        let features = request.required_features(&history)?;
        let admission = state.operations.acquire_sized(
            &access,
            crate::operations::RoutingRequest {
                id: context.id,
                model: request.model.clone(),
                original_model: context.original_model.clone(),
                streaming: request.stream,
                compaction: request.compact.then(|| {
                    context.identity_headers.compaction_trigger(
                        request.compaction_body.as_ref().unwrap_or(&Value::Null),
                    )
                }),
                endpoint: context.endpoint.clone(),
                client_transport: context.endpoint.as_ref().map(|_| {
                    if context.websocket {
                        "ws"
                    } else if request.stream {
                        "sse"
                    } else {
                        "http"
                    }
                    .into()
                }),
                original_reasoning_effort,
                reasoning_effort: request.reasoning["effort"].as_str().map(str::to_owned),
                service_tier: request.service_tier.clone(),
                user_agent: context.user_agent.clone(),
                subagent_kind: request
                    .subagent_kind
                    .clone()
                    .or_else(|| context.subagent_kind.clone()),
                class: if request.previous.is_some() && replay.is_some() {
                    crate::operations::RequestClass::NativeSession
                } else if features.iter().any(|f| {
                    matches!(
                        f,
                        crate::operations::Feature::ImageInput
                            | crate::operations::Feature::AudioInput
                            | crate::operations::Feature::ImageGeneration
                    )
                }) {
                    crate::operations::RequestClass::Multimodal
                } else if request.tools.is_empty() {
                    crate::operations::RequestClass::Text
                } else {
                    crate::operations::RequestClass::Tools
                },
                features,
                parent_affinity: affinity::parent(&context, &request),
                soft_affinity: if crate::native_cache::enabled() || binding.is_none() {
                    affinity::routing(&context, &request, &history)
                } else {
                    None
                },
            },
            binding.as_ref().map(|b| b.account),
            history_bytes.max(request.body_bytes),
        );
        state
            .profiles
            .continuation_admission(&access, &request, &history, admission)
            .await?
    };
    let access = lease.dispatched_access(access);
    let account = lease
        .account_id
        .ok_or_else(|| invalid("调度未选择实例。"))?;
    let provider = lease
        .provider
        .clone()
        .ok_or_else(|| invalid("实例路由缺失。"))?;
    let current_binding = storage::Binding {
        account,
        model: request.model.clone(),
        provider: reuse::provider_digest(&provider)?,
    };
    if let Err(error) = state.check_route_loop(&provider.base_url).await {
        return lease.complete(Err(error));
    }
    if let Some(plan) = &replay
        && let Err(error) = plan.check_sources(&state.operations)
    {
        return lease.complete(Err(error));
    }
    if let Some(plan) = &replay {
        request.omitted = plan.omissions(account);
    }
    if binding.as_ref().is_some_and(|b| b != &current_binding) {
        return lease.complete(Err(Error::new(
            "RESPONSE_CHAIN_MISMATCH",
            "原响应账户或路由已变化；请重新开始会话。",
        )));
    }
    if let Err(e) = state.operations.check_active_inference_route(
        lease.request_id(),
        account,
        &access,
        &provider,
        &request.model,
    ) {
        return lease.complete(Err(e));
    }
    if let Some(control) = &request.control {
        control.set_authorization(state.operations.clone(), access.clone());
        control.bind_account(account, &request.model);
    }
    let transport = if request.compact {
        state.operations.record_direct_transport(
            lease.request_id(),
            "http",
            "客户端压缩通过远程压缩接口执行",
        )
    } else {
        state
            .operations
            .record_upstream_transport(lease.request_id(), "native")
    };
    if let Err(error) = transport {
        return lease.complete(Err(error));
    }
    let id = lease.request_id().to_string();
    // A replay does not renew the old route. Only an accepted response may
    // republish the matching input fingerprints on the new account.
    if replay.is_none()
        && let Err(error) = state
            .responses
            .renew(&access, &request.model, &keys, &current_binding)
    {
        return lease.complete(Err(error));
    }
    // The parsed transcript is immutable after admission. Reuse its sorted,
    // deduplicated fingerprints and hash only subsequent steering additions.
    let mut input = HistoryInput::new(keys, replay);
    if let Err(error) = state
        .operations
        .record_parameter_handling(lease.request_id(), &request.parameter_handling)
    {
        return lease.complete(Err(error));
    }
    // Keep administrative cancellation separate from dropping the downstream
    // stream. Both stop execution immediately, only the latter permits reuse.
    let stop = state.shutdown.child_token();
    let registration = state.profiles.register_inference(account, stop.clone())?;
    let cancel = stop.child_token();
    let guard = CancelOnDrop(cancel.clone());
    request.connection = Some(request::Connection {
        stop,
        client: cancel.clone(),
    });
    let job = RequestJob {
        request_id: lease.request_id(),
        account,
        access: access.clone(),
        provider,
        model: request.model.clone(),
    };
    let (tx, rx) = mpsc::channel(16);
    state.tasks.clone().spawn(async move {
        let _registration = registration;
        let execution_cancel = cancel.child_token();
        let (native_tx, mut native_rx) = mpsc::channel::<Value>(16);
        let sse = request.stream && cache.is_none();
        let mut started_id = None;
        let pump = async {
            let mut terminal = None;
            let mut sequence = 0;
            let mut access_error = None;
            // One monitor for this request, including silent generation and a
            // backpressured client. Check revocation before forwarding each event.
            let revoked = state.operations.active_route_lost(&job, None);
            tokio::pin!(revoked);
            loop {
                let mut event = tokio::select! {
                    biased;
                    error = &mut revoked => {
                        access_error = Some(error);
                        execution_cancel.cancel();
                        break;
                    }
                    event = native_rx.recv() => match event { Some(event) => event, None => break },
                };
                if request.compact_endpoint && event["type"] == "response.completed" {
                    event["response"]["object"] = json!("response.compaction");
                }
                sequence = event["sequence_number"].as_u64().unwrap_or(sequence) + 1;
                if sse && started_id.is_none() {
                    started_id = event["response"]["id"].as_str()
                        .filter(|id| !id.is_empty() && id.len() <= 512).map(str::to_owned);
                }
                if matches!(
                    event["type"].as_str(),
                    Some("response.completed" | "response.failed" | "response.incomplete")
                ) {
                    terminal = Some(event);
                    continue;
                }
                let delivery = tokio::select! {
                    biased;
                    error = &mut revoked => {
                        access_error = Some(error);
                        execution_cancel.cancel();
                        break;
                    }
                    result = send(&tx, event, &cancel) => result,
                };
                if let Err(error) = delivery {
                    if error.code == "STREAM_CONSUMER_CLOSED" {
                        cancel.cancel();
                    } else {
                        execution_cancel.cancel();
                    }
                    break;
                }
            }
            (terminal, sequence, access_error)
        };
        let work = state.profiles.direct_response(
            &job,
            &state.operations,
            &request,
            &history,
            native_tx,
            execution_cancel.clone(),
            &context,
        );
        let (result, (terminal, sequence, access_error)) = tokio::join!(work, pump);
        let mut response_error = access_error.or_else(|| job.revalidate(&state.operations).err());
        let access_denied = response_error.is_some();
        let incomplete = result
            .model
            .as_ref()
            .is_ok_and(|s| s.outcome == "incomplete")
            && result.cleanup_error.is_none();
        let completed = result.model.as_ref().is_ok_and(|s| s.outcome == "completed")
            && terminal.as_ref().is_some_and(|event| event["type"] == "response.completed");
        let mut prediction_source = None;
        let mut completed_affinity = None;
        if !access_denied && (completed || result.error().is_none() || incomplete) {
            if let Some(event) = &terminal {
                let _steer_limits = request.control.as_ref().map(|control| {
                    let (items, limits) = control.take_additions();
                    if !input.is_mixed_compaction() && !items.is_empty() {
                        input.encrypted.extend(Store::encrypted_history_keys(&items));
                    }
                    history.extend(items);
                    limits
                });
                if !input.is_replay() || completed || incomplete {
                    response_error = state.responses
                        .remember_output(&access, input, &event["response"], &current_binding)
                        .err();
                }
                if completed && !cancel.is_cancelled() {
                    prediction_source = state.profiles.prediction_source(
                        &job, &request, &history, &event["response"],
                    );
                }
                if request.compact {
                    history = if request.tools.is_empty() {
                        vec![]
                    } else {
                        vec![
                            json!({"type":"additional_tools","role":"developer","tools":request.tools}),
                        ]
                    };
                }
                completed_affinity = if crate::native_cache::enabled() || request.control.as_ref().is_some_and(|c| c.output_prefix() != 0) {
                    None
                } else {
                    affinity::completed(&request, &history, &event["response"])
                };
                if response_error.is_none() {
                    if let Some(cache) = &cache {
                        response_error = cache
                            .save_with_prefix(
                                &access,
                                history,
                                &event["response"],
                                Some(current_binding),
                                None,
                                request.control.as_ref().map_or(0, |c| c.output_prefix()),
                                context.native_handoff.pending_tool(),
                            )
                            .err();
                    }
                }
            } else {
                response_error = Some(missing_terminal());
            }
        }
        // Refuse a revoked route or a conflicting encrypted history even if
        // generation finished. An optional cache write cannot undo completion.
        let notice = if completed && !access_denied && response_error.as_ref()
            .is_some_and(|e| matches!(e.code.as_str(),"RESPONSE_STORAGE"|"RESPONSE_STORAGE_FULL")) {
            response_error.take()
        } else { None };
        let settled = lease.finish_observed(&result, response_error.as_ref(), notice.as_ref(), context.native_execution.get());
        if settled.is_ok() && response_error.is_none() && result.error().is_none() {
            if let Some(source) = prediction_source {
                state.profiles.remember_prediction_source(source);
            }
            if let Some(digest) = completed_affinity {
                state.operations.remember_soft_affinity(
                    &access,
                    &request.model,
                    digest,
                    account,
                    &job.provider,
                );
            }
        }
        let failure = response_error
            .or_else(|| if completed || incomplete { None } else { result.error() })
            .or_else(|| if completed { None } else { settled.err() });
        let output = if let Some(e) = failure {
            if e.code == "NATIVE_TOOL_SCOPE" {
                crate::service_log::event!(
                    "{}",
                    json!({"event":"native_tool_scope_rejected","requestId":context.id,"code":e.code,"message":e.message})
                );
            }
            // Codex parses rate limits and terminal provider codes on response.failed.
            let failed_sse = sse && (request.compact || matches!(e.code.as_str(),
                "UPSTREAM_TIMEOUT" | "UPSTREAM_INVALID_RESPONSE" | "UPSTREAM_CONNECTION_FAILED" |
                "UPSTREAM_CONTEXT_LENGTH_EXCEEDED" | "UPSTREAM_QUOTA_EXHAUSTED" | "UPSTREAM_RATE_LIMITED" |
                "UPSTREAM_SCOPED_QUOTA_EXHAUSTED" |
                "UPSTREAM_CAPACITY" | "UPSTREAM_POLICY_CAPACITY" | "UPSTREAM_WS_EXPIRED" |
                "UPSTREAM_PREVIOUS_RESPONSE_NOT_FOUND"));
            let terminal = terminal.or_else(|| failed_sse.then(|| json!({
                "sequence_number":sequence, "request_id":context.id,
                "response":{
                    "id":started_id.unwrap_or_else(|| format!("resp_{}", context.id.simple())),
                    "object":"response", "created_at":crate::now_ms()/1000,
                    "model":request.model, "output":[], "store":false,
                    "usage":result.model.as_ref().ok().and_then(|s|s.usage.as_ref()).map(|u|u.responses())
                }
            })));
            let mut event = failure_event(terminal, &e, context.id, sequence);
            if event["type"] == "response.failed" {
                if access_denied || request.compact {
                    event["response"]["output"] = json!([]);
                }
                if e.code == "UPSTREAM_RATE_LIMITED" {
                    event["response"]["error"]["code"] = json!("rate_limit_exceeded");
                }
                if let Some(seconds) = e.retry_seconds() {
                    event["response"]["error"]["headers"] = json!({"Retry-After":seconds.to_string()});
                }
            } else if let (Some(tx), Some(deadline)) = (advice, e.retry_after) {
                let _ = tx.send(deadline);
            } else if let Some(seconds) = e.retry_seconds() {
                event["headers"] = json!({"Retry-After":seconds.to_string()});
            }
            event
        } else {
            terminal.unwrap()
        };
        if output["type"] != "response.completed" {
            let (transport, status, body) = if cache.is_some() {
                let mut body = output.clone();
                websocket::normalize_error_event(&mut body);
                if let Some(lane) = request.original["body"]["stream_id"].as_str() {
                    body["stream_id"] = json!(lane);
                }
                ("websocket", None, body)
            } else if request.stream {
                ("sse", Some(200), output.clone())
            } else if output["type"] == "error" {
                let (status, body) = crate::client_api::client_error_payload(&Error::new(
                    output["code"]
                        .as_str()
                        .unwrap_or("UPSTREAM_INVALID_RESPONSE"),
                    output["message"].as_str().unwrap_or("原生响应失败。"),
                ));
                ("http", Some(status.as_u16()), body)
            } else {
                ("http", Some(200), output["response"].clone())
            };
            let body = if request.compact {
                json!({"type":output["type"],"error":{"code":output.get("code").unwrap_or(&output["response"]["error"]["code"])}})
            } else {
                body
            };
            let _ = state.operations.record_failure_content(
                context.id,
                Some(&request.original),
                &body,
                transport,
                status,
            );
        }
        // A policy/user cancellation stops native work, but an attached consumer
        // must still receive its failure terminal. Disconnected consumers fail
        // the bounded send immediately; service shutdown cancels delivery too.
        let keep_native = output["type"] == "response.completed"
            && result.cleanup_error.is_none()
            && !cancel.is_cancelled()
            && !execution_cancel.is_cancelled();
        if keep_native {
            context.native_handoff.publish();
        }
        let delivered = send(&tx, output, &state.shutdown).await.is_ok();
        context.native_handoff.finish(keep_native && delivered);
        let _ = state.operations.record_delivery(context.id, delivered);
    });
    Ok((rx, guard, id))
}

pub async fn retrieve(
    State(state): State<Arc<AdminState>>,
    Extension(access): Extension<ClientAccess>,
    Path(id): Path<String>,
) -> Response {
    match state.responses.get(&access, &id) {
        Ok(v) => Json(v).into_response(),
        Err(e) => crate::client_api::client_error(e),
    }
}
pub async fn delete(
    State(state): State<Arc<AdminState>>,
    Extension(access): Extension<ClientAccess>,
    Path(id): Path<String>,
) -> Response {
    match state.responses.delete(&access, &id) {
        Ok(()) => Json(json!({"id":id,"object":"response.deleted","deleted":true})).into_response(),
        Err(e) => crate::client_api::client_error(e),
    }
}
async fn send(tx: &mpsc::Sender<Value>, v: Value, cancel: &CancellationToken) -> Result<()> {
    tokio::select! {
        _ = cancel.cancelled() => Err(Error::new("REQUEST_CANCELLED", "请求已取消。")),
        result = tokio::time::timeout(crate::streaming::CLIENT_WRITE_TIMEOUT, tx.send(v)) => {
            result
                .map_err(|_| Error::new("STREAM_BACKPRESSURE", "客户端读取超时。"))?
                .map_err(|_| Error::new("STREAM_CONSUMER_CLOSED", "客户端已断开。"))
        }
    }
}

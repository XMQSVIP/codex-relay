//! Responses wire protocol on the ingress socket, sharing the HTTP execution path.
mod ingress;
mod steering;
use super::RequestLimit;
use super::{Request, Store, control::Control, storage::Continuation};
use crate::{
    admin::AdminState,
    error::{Error, Result},
    inference::CancelOnDrop,
    operations::ClientAccess,
    streaming::CLIENT_WRITE_TIMEOUT,
};
use axum::{
    extract::{Extension, State, ws::WebSocketUpgrade},
    http::HeaderMap,
    response::Response,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
    time::Duration,
};
use tokio::{sync::mpsc, task::JoinSet};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message,
        handshake::derive_accept_key,
        protocol::{Role, WebSocketConfig},
    },
};
use tokio_util::sync::CancellationToken;

type LaneId = Option<String>;

const SOCKET_IDLE: Duration = Duration::from_secs(3600);

// A lane remains busy through delivery of its last event. Only the transition
// back to no active or queued work starts a new idle period. Pings do not.
#[derive(Default)]
struct IdleDeadline(Option<tokio::time::Instant>);
impl IdleDeadline {
    fn update(&mut self, busy: bool) {
        if busy {
            self.0 = None;
        } else {
            self.0
                .get_or_insert_with(|| tokio::time::Instant::now() + SOCKET_IDLE);
        }
    }
    async fn elapsed(&self) {
        match self.0 {
            Some(deadline) => tokio::time::sleep_until(deadline).await,
            None => std::future::pending().await,
        }
    }
}
struct Pending {
    event_id: Option<Arc<str>>,
    frame: Value,
    bytes: usize,
    limit: RequestLimit,
    debug: Option<crate::debug_capture::WebSocketRequest>,
}

#[derive(Default)]
struct Lane {
    last_finished: Option<tokio::time::Instant>,
    queue: VecDeque<Pending>,
    active: Option<(Arc<Control>, Option<String>)>,
}
enum Signal {
    Event(LaneId, Value),
    Done(LaneId, Option<Arc<str>>, Option<Error>),
}

// Keep the default lane and the latest replay points for up to 32 named
// lanes. Only replace a completely drained lane, never an active FIFO.
fn replaceable_lane(lanes: &HashMap<LaneId, Lane>, id: &LaneId) -> Result<Option<String>> {
    if id.is_none() || lanes.contains_key(id) || lanes.keys().flatten().count() < 32 {
        return Ok(None);
    }
    let oldest = lanes
        .iter()
        .filter(|(name, lane)| name.is_some() && lane.active.is_none() && lane.queue.is_empty())
        .min_by_key(|(_, lane)| lane.last_finished)
        .and_then(|(name, _)| name.clone());
    oldest
        .map(Some)
        .ok_or_else(|| super::invalid("单连接最多同时使用 32 个命名 stream_id。"))
}

#[derive(Default)]
struct EventIds {
    seen: HashSet<Arc<str>>,
    completed: VecDeque<Arc<str>>,
}
impl EventIds {
    const LIMIT: usize = 4096;

    fn reserve(&mut self, id: &str) -> Result<Arc<str>> {
        if id.len() > 256 || self.seen.contains(id) {
            return Err(super::invalid("event_id 重复或超过 256 字节。"));
        }
        // Completion order matters. One slow lane can outlive thousands of
        // requests elsewhere and its ID must remain reserved throughout.
        if self.seen.len() >= Self::LIMIT {
            let old = self
                .completed
                .pop_front()
                .ok_or_else(|| super::invalid("待处理 event_id 已达到容量上限。"))?;
            self.seen.remove(&old);
        }
        let id = Arc::<str>::from(id);
        self.seen.insert(id.clone());
        Ok(id)
    }
}
type Recent = (HashMap<String, (LaneId, Arc<Control>)>, VecDeque<String>);

fn interrupt_event(
    frame: &Value,
    lanes: &HashMap<LaneId, Lane>,
    recent: &Recent,
) -> impl std::future::Future<Output = Value> + use<> {
    let response = frame["response_id"].clone();
    let mut selected_lane = None;
    let selected = (|| {
        let response_id = response
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 256)
            .ok_or_else(|| super::invalid("response.interrupt 缺少有效 response_id。"))?;
        if frame["mode"] != "discard_partial_items" {
            return Err(super::invalid(
                "response.interrupt.mode 仅支持 discard_partial_items。",
            ));
        }
        let (lane, control) = lanes
            .iter()
            .find_map(|(lane, state)| {
                state
                    .active
                    .as_ref()
                    .filter(|(_, id)| id.as_deref() == Some(response_id))
                    .map(|(control, _)| (lane.clone(), control.clone()))
            })
            .or_else(|| recent.0.get(response_id).cloned())
            .ok_or_else(|| Error::new("RESPONSE_NOT_ACTIVE", "当前连接没有该响应。"))?;
        if frame.get("stream_id").is_some() && lane_id(frame)? != lane {
            return Err(Error::new(
                "RESPONSE_CHAIN_MISMATCH",
                "中断的 stream_id 与 response_id 不匹配。",
            ));
        }
        selected_lane = lane;
        Ok(control)
    })();
    async move {
        let result: Result<()> = match selected {
            Ok(control) => control.interrupt().await,
            Err(error) => Err(error),
        };
        let mut event = match result {
            Ok(()) => json!({"type":"response.interrupt.accepted","response_id":response}),
            Err(error) => {
                json!({"type":"response.interrupt.failed","response_id":response,"error":{"code":error.code,"message":error.message}})
            }
        };
        if let Some(lane) = selected_lane {
            event["stream_id"] = json!(lane);
        }
        event
    }
}
pub async fn endpoint(
    State(state): State<Arc<AdminState>>,
    Extension(access): Extension<ClientAccess>,
    Extension(context): Extension<crate::execution::RequestContext>,
    headers: HeaderMap,
    // Preserve the raw upgrade handle before Axum consumes it during
    // handshake validation. Its WebSocket wrapper exposes only static limits.
    upgrade: Option<Extension<hyper::upgrade::OnUpgrade>>,
    _validated: WebSocketUpgrade,
) -> Response {
    let cache = Arc::new(Store::default());
    if let Err(error) = state.responses.connect_cache(&cache) {
        return crate::client_api::client_error(error);
    }
    let client_agent = crate::client_api::client_user_agent(&headers).map(str::to_owned);
    let key = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("")
        .to_owned();
    let Some(Extension(upgrade)) = upgrade else {
        return crate::client_api::client_error(super::invalid("无法建立 WebSocket 连接。"));
    };
    // The Responses route accepts GET upgrades only. Axum has checked the
    // required handshake fields, including Sec-WebSocket-Key.
    let accept = derive_accept_key(headers[axum::http::header::SEC_WEBSOCKET_KEY].as_bytes());
    tokio::spawn(async move {
        let Ok(upgraded) = upgrade.await else { return };
        let task = state.tasks.clone().spawn(async move {
            let _ = session(
                hyper_util::rt::TokioIo::new(upgraded),
                state,
                access,
                key,
                client_agent,
                context.user_agent,
                context.subagent_kind,
                context.identity_headers,
                cache,
            )
            .await;
        });
        let _ = task.await;
    });
    Response::builder()
        .status(axum::http::StatusCode::SWITCHING_PROTOCOLS)
        .header("connection", "upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-accept", accept)
        .body(axum::body::Body::empty())
        .unwrap()
}
fn lane_id(frame: &Value) -> Result<LaneId> {
    match frame.get("stream_id") {
        None => Ok(None),
        Some(Value::String(id))
            if !id.is_empty()
                && id.len() <= 256
                && id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c)) =>
        {
            Ok(Some(id.clone()))
        }
        _ => Err(super::invalid(
            "stream_id 必须是 1–256 个字母、数字、下划线、点或连字符。",
        )),
    }
}
pub(super) fn error_event(error: Error) -> Value {
    // The official client only treats an error frame as terminal when it has
    // an HTTP-style status. Without it, remote compaction waits for idle timeout.
    let (status, mut event) = crate::client_api::client_error_payload(&error);
    if error.code == "RESPONSE_NOT_FOUND" {
        event["error"]["code"] = json!("previous_response_not_found");
    }
    event["type"] = json!("error");
    event["status"] = json!(status.as_u16());
    event["code"] = event["error"]["code"].clone();
    if let Some(seconds) = error.retry_seconds() {
        event["headers"] = json!({"Retry-After":seconds.to_string()});
    }
    event["message"] = Value::String(error.message);
    event
}

// Enrich relay errors at the WebSocket boundary, preserving request and sequence IDs.
pub(super) fn normalize_error_event(event: &mut Value) {
    if event["type"] == "error" && event["error"].is_null() {
        let mut wire = error_event(Error::new(
            event["code"].as_str().unwrap_or("UPSTREAM_REQUEST_FAILED"),
            event["message"].as_str().unwrap_or("原生请求失败。"),
        ));
        for field in ["status", "code", "error"] {
            event[field] = wire[field].take();
        }
    }
}

async fn emit(tx: &mpsc::Sender<Signal>, lane: &LaneId, mut event: Value) -> Result<()> {
    // Some providers return an error object in a successful JSON or SSE
    // response. Downstream clients need an HTTP error status to stop waiting.
    if event["type"] == "error" && !matches!(event["status"].as_u64(), Some(400..=599)) {
        event["status"] = json!(502);
    }
    let _ = DEBUG_CAPTURE.try_with(|capture| {
        if let Some(capture) = &mut *capture.lock().unwrap() {
            if let Some(lane) = lane {
                event["stream_id"] = json!(lane);
            }
            capture.response_frame(&event);
        }
    });
    tokio::time::timeout(
        CLIENT_WRITE_TIMEOUT,
        tx.send(Signal::Event(lane.clone(), event)),
    )
    .await
    .map_err(|_| Error::new("STREAM_BACKPRESSURE", "WebSocket 客户端读取超时。"))?
    .map_err(|_| Error::new("STREAM_CONSUMER_CLOSED", "WebSocket 已关闭。"))
}
tokio::task_local! {
    static DEBUG_CAPTURE: std::sync::Mutex<Option<crate::debug_capture::Capture>>;
}
#[allow(clippy::too_many_arguments)]
async fn execute(
    state: Arc<AdminState>,
    access: ClientAccess,
    cache: Arc<Store>,
    pending: Pending,
    lane: LaneId,
    control: Arc<Control>,
    tx: mpsc::Sender<Signal>,
    cancel: CancellationToken,
    user_agent: Option<String>,
    subagent_kind: Option<String>,
    identity_headers: super::affinity::identity::Headers,
) -> Result<()> {
    let id = uuid::Uuid::new_v4();
    let Pending {
        frame,
        limit: body_limit,
        debug,
        ..
    } = pending;
    let capture = debug.and_then(|debug| debug.start(state.operations.clone(), id, &frame));
    DEBUG_CAPTURE
        .scope(std::sync::Mutex::new(capture), async move {
            let debug_lane = lane.clone();
            let result = execute_inner(
                state,
                access,
                cache,
                frame,
                body_limit,
                lane,
                control,
                tx,
                cancel,
                user_agent,
                subagent_kind,
                identity_headers,
                id,
            )
            .await;
            DEBUG_CAPTURE.with(|capture| {
                if let Some(capture) = &mut *capture.lock().unwrap() {
                    if let Err(error) = &result {
                        let mut event = error_event(error.clone());
                        if let Some(lane) = debug_lane {
                            event["stream_id"] = json!(lane);
                        }
                        capture.response_frame(&event);
                    } else {
                        capture.complete();
                    }
                }
            });
            result
        })
        .await
}
#[allow(clippy::too_many_arguments)]
async fn execute_inner(
    state: Arc<AdminState>,
    access: ClientAccess,
    cache: Arc<Store>,
    mut frame: Value,
    body_limit: RequestLimit,
    lane: LaneId,
    control: Arc<Control>,
    tx: mpsc::Sender<Signal>,
    cancel: CancellationToken,
    user_agent: Option<String>,
    subagent_kind: Option<String>,
    identity_headers: super::affinity::identity::Headers,
    debug_id: uuid::Uuid,
) -> Result<()> {
    let subagent_kind = crate::subagent::from_body(&frame).or(subagent_kind);
    let generate = match frame.get("generate") {
        None => true,
        Some(Value::Bool(value)) => *value,
        _ => return Err(super::invalid("generate 必须是布尔值。")),
    };
    let original = Arc::new(crate::operations::request_content::request_snapshot(&frame));
    state.files.resolve(&access, &mut frame, &body_limit)?;
    let direct_candidate = {
        // Merely checking whether the connection owns this response must not
        // materialize the transcript. Admission rechecks ownership on replay.
        let previous = frame["previous_response_id"]
            .as_str()
            .and_then(|id| cache.cached(&access, id).ok());
        let direct = previous.is_none() && crate::upstream::dispatch::has_routes(&state, &access);
        if !direct {
            let previous = previous.or_else(|| {
                frame["previous_response_id"]
                    .as_str()
                    .and_then(|id| state.responses.cached(&access, id).ok())
            });
            if let Some(entry) = previous {
                entry.prepare_replay(&mut frame, &body_limit)?;
            }
        }
        direct
    };
    // Store the caller's model in warmup defaults. Every frame resolves it
    // afresh, exactly once, including when a mixed group selects native.
    let original_model = state.operations.apply_model_mapping(&access, &mut frame)?;
    let native_prewarm = if !generate && direct_candidate {
        crate::upstream::dispatch::native_prewarm_route(&state, &access, &frame)?
            .map(|(account, provider)| {
                Ok::<_, Error>(super::storage::Binding {
                    account,
                    model: frame["model"].as_str().unwrap().into(),
                    provider: super::reuse::provider_digest(&provider)?,
                })
            })
            .transpose()?
    } else {
        None
    };
    let mut admission = None;
    if native_prewarm.is_none() && direct_candidate {
        let mut context = crate::execution::RequestContext {
            id: debug_id,
            original_model: original_model.clone(),
            body_limit: Some(body_limit.clone()),
            endpoint: Some("/v1/responses".into()),
            websocket: true,
            identity_headers,
            user_agent: user_agent.clone(),
            subagent_kind: subagent_kind.clone(),
            ..Default::default()
        };
        // Admission may still choose a native route. Preserve only the fields
        // changed for direct forwarding, not a second copy of all input images.
        let original_stream = frame
            .as_object_mut()
            .unwrap()
            .insert("stream".into(), json!(true));
        let background = frame["background"] == true;
        access.apply_fast_mode(&mut frame);
        let mut raw = crate::upstream::dispatch::Raw::json("responses", frame)?;
        let lease = crate::upstream::dispatch::prepare(&state, &access, &context, &mut raw).await?;
        if lease
            .provider
            .as_ref()
            .is_some_and(|p| p.execution == crate::provider::Execution::ApiKey)
        {
            let response = crate::upstream::dispatch::forward(
                state.clone(),
                access.clone(),
                context,
                raw,
                lease,
            )
            .await;
            let status = response.status();
            let sse = response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| crate::http_media::is_type(v, "text/event-stream"));
            let mut stream = response.into_body().into_data_stream();
            let mut parser = crate::upstream::dispatch::Events::responses();
            let mut document = Vec::new();
            let mut saw_terminal = false;
            loop {
                let chunk =
                    tokio::select! {_=cancel.cancelled()=>return Ok(()),chunk=stream.next()=>chunk};
                let Some(chunk) = chunk else {
                    break;
                };
                let chunk = chunk.map_err(crate::upstream::dispatch::body_error)?;
                if sse {
                    for mut event in parser.push(&chunk)? {
                        let kind = event["type"].as_str().unwrap_or("");
                        let terminal = crate::upstream::dispatch::response_terminal(kind);
                        if kind == "response.cancelled" {
                            event =
                                error_event(Error::new("REQUEST_CANCELLED", "上游响应已取消。"));
                        } else if kind == "error"
                            && !status.is_success()
                            && event["status"].is_null()
                        {
                            event["status"] = json!(status.as_u16());
                        }
                        emit(&tx, &lane, event).await?;
                        if terminal {
                            saw_terminal = true;
                            break;
                        }
                    }
                } else {
                    document.extend_from_slice(&chunk);
                }
            }
            // HTTP can signal failure through headers alone. A WebSocket
            // client still needs one terminal event on its own stream_id.
            if sse && !saw_terminal {
                if status.is_success() {
                    return Err(Error::new(
                        "UPSTREAM_INVALID_RESPONSE",
                        "上游流未返回终态。",
                    ));
                }
                let mut event = error_event(crate::upstream::status_error(status));
                event["status"] = json!(status.as_u16());
                emit(&tx, &lane, event).await?;
            } else if !sse {
                let event = if status.is_success() {
                    let mut value = crate::upstream::dispatch::parse_document(&document)?;
                    let kind =
                        crate::upstream::dispatch::json_response_event_type(&value, background)?;
                    if kind == "error" {
                        let mut event = json!({"type":"error"});
                        event["error"] = value["error"].take();
                        event
                    } else {
                        let mut event = json!({"type":kind});
                        event["response"] = value;
                        event
                    }
                } else {
                    let value: Value = serde_json::from_slice(&document)
                        .unwrap_or_else(|_| json!({"message":"上游未返回 JSON。"}));
                    json!({"type":"error","status":status.as_u16(),"error":value.get("error").unwrap_or(&value)})
                };
                emit(&tx, &lane, event).await?;
            }
            return Ok(());
        }
        if !generate {
            return lease.complete(Err(Error::new(
                "ROUTE_CHANGED",
                "预热期间路由已改变，请重新预热。",
            )));
        }
        raw.admit_native(&mut context, lease);
        frame = raw.value;
        if let Some(stream) = original_stream {
            frame["stream"] = stream;
        } else {
            frame.as_object_mut().unwrap().remove("stream");
        }
        admission = context.admission;
    }
    if frame.get("input").is_none() {
        frame["input"] = json!([]);
    }
    // Keep client warmup defaults separate from the key's current forced tier.
    let mut defaults = serde_json::Map::new();
    if !generate {
        for (key, value) in frame.as_object().unwrap() {
            if !matches!(
                key.as_str(),
                "type"
                    | "generate"
                    | "stream_id"
                    | "previous_response_id"
                    | "input"
                    | "event_id"
                    | "store"
                    | "stream"
            ) {
                defaults.insert(key.clone(), value.clone());
            }
        }
    }
    access.apply_fast_mode(&mut frame);
    let mut request = Request::parse_with_headers(frame, identity_headers)?;
    // Warmup defaults must not turn a later unmarked request into a subagent.
    request.subagent_kind = subagent_kind.clone();
    request.original = original;
    if !access.allows(&request.model) {
        return Err(Error::new("MODEL_NOT_ALLOWED", "此密钥未授权该模型。"));
    }
    if !generate {
        let prior = match &request.previous {
            Some(id) => cache
                .continuation(&access, id)
                .or_else(|_| state.responses.continuation(&access, id))?,
            None => Continuation {
                history: vec![],
                binding: None,
            },
        };
        if prior
            .binding
            .as_ref()
            .is_some_and(|b| b.model != request.model)
        {
            return Err(Error::new(
                "RESPONSE_CHAIN_MISMATCH",
                "预热不能更改已有响应链的模型。",
            ));
        }
        let mut history = prior.history;
        history.append(&mut request.input);
        let binding = state
            .responses
            .binding_for_history(&access, &request.model, &history)?
            .or(prior.binding)
            .or(native_prewarm);
        super::request::resolve_local_ids(&mut history)?;
        super::request::validate_history(&history)?;
        let resolved = request.with_history(&history)?;
        resolved.required_features(&history)?;
        if let Some(model) = original_model {
            defaults.insert("model".into(), Value::String(model));
        }
        let response = json!({"id":format!("resp_{}",uuid::Uuid::new_v4().simple()),"object":"response","created_at":crate::now_ms()/1000,"status":"completed","model":request.model,"output":[],"usage":null,"tools":request.tools,"store":request.store,"previous_response_id":request.previous});
        cache.save_bound(
            &access,
            history,
            &response,
            binding,
            Some(Value::Object(defaults)),
        )?;
        cache.pin_latest(lane.as_deref(), response["id"].as_str().unwrap());
        let mut initial =
            json!({"type":"response.created","sequence_number":0,"response":response});
        initial["response"]["status"] = json!("in_progress");
        emit(&tx, &lane, initial).await?;
        let mut done = json!({"type":"response.completed","sequence_number":1});
        done["response"] = response;
        return emit(&tx, &lane, done).await;
    }
    request.stream = true;
    request.control = Some(control);
    let context = crate::execution::RequestContext {
        id: debug_id,
        original_model,
        body_limit: Some(body_limit),
        endpoint: Some("/v1/responses".into()),
        websocket: true,
        identity_headers,
        user_agent,
        subagent_kind,
        admission,
        ..Default::default()
    };
    let (events, guard, _) = tokio::select! {
        _=cancel.cancelled()=>return Ok(()),
        result=super::start(state,access,request,context,Some(cache.clone()),None)=>result?,
    };
    let _guard = guard;
    forward_events(events, &cache, &tx, &lane, &cancel).await
}

async fn forward_events(
    mut events: mpsc::Receiver<Value>,
    cache: &Store,
    tx: &mpsc::Sender<Signal>,
    lane: &LaneId,
    cancel: &CancellationToken,
) -> Result<()> {
    loop {
        let mut event = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(()),
            event = events.recv() => event.ok_or_else(super::missing_terminal)?,
        };
        if matches!(
            event["type"].as_str(),
            Some("response.completed" | "response.incomplete")
        ) {
            if let Some(id) = event["response"]["id"].as_str() {
                cache.pin_latest(lane.as_deref(), id);
            }
        }
        normalize_error_event(&mut event);
        let terminal = crate::upstream::dispatch::response_terminal(
            event["type"].as_str().unwrap_or_default(),
        );
        emit(tx, lane, event).await?;
        if terminal {
            return Ok(());
        }
    }
}
#[allow(clippy::too_many_arguments)]
async fn session(
    io: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    state: Arc<AdminState>,
    owner: ClientAccess,
    key: String,
    client_agent: Option<String>,
    user_agent: Option<String>,
    subagent_kind: Option<String>,
    identity_headers: super::affinity::identity::Headers,
    cache: Arc<Store>,
) -> Result<()> {
    let cancel = state.shutdown.child_token();
    let _guard = CancelOnDrop(cancel.clone());
    let mut lanes: HashMap<LaneId, Lane> = HashMap::new();
    let mut recent: Recent = Default::default();
    let (tx, mut rx) = mpsc::channel(32);
    let (reader, writer) = tokio::io::split(io);
    let frames = tokio_util::codec::FramedRead::new(
        reader,
        ingress::Ingress::new(state.clone(), tx.clone()),
    );
    let guarded = tokio::io::join(tokio_util::io::StreamReader::new(frames), writer);
    let config = WebSocketConfig::default()
        .max_message_size(None)
        .max_frame_size(None);
    let mut socket = WebSocketStream::from_raw_socket(guarded, Role::Server, Some(config)).await;
    let mut tasks = JoinSet::new();
    let (steering, worker) = steering::SteeringQueue::new(tx.clone(), cancel.clone());
    tasks.spawn(worker);
    let mut queued_bytes = 0usize;
    let mut event_ids = EventIds::default();
    let revoked = state.operations.socket_key_lost(owner.key_id);
    tokio::pin!(revoked);
    let mut idle = IdleDeadline::default();
    loop {
        // FIFO within a lane; different lanes share the normal admission limits.
        let mut busy = false;
        for (id, lane) in &mut lanes {
            if lane.active.is_some() {
                busy = true;
                continue;
            }
            let Some(mut pending) = lane.queue.pop_front() else {
                continue;
            };
            busy = true;
            let event_id = pending.event_id.take();
            queued_bytes = queued_bytes.saturating_sub(pending.bytes);
            let access = match state.operations.authenticate_api_key(&key) {
                Ok(access) if access.key_id == owner.key_id => access,
                _ => {
                    cancel.cancel();
                    break;
                }
            };
            let control = Arc::new(Control::default());
            control.set_authorization(state.operations.clone(), access.clone());
            let user_agent = user_agent.clone();
            let subagent_kind = subagent_kind.clone();
            lane.active = Some((control.clone(), None));
            let (state, cache, tx, cancel, id) = (
                state.clone(),
                cache.clone(),
                tx.clone(),
                cancel.clone(),
                id.clone(),
            );
            tasks.spawn(async move {
                let result = execute(
                    state,
                    access,
                    cache,
                    pending,
                    id.clone(),
                    control.clone(),
                    tx.clone(),
                    cancel,
                    user_agent,
                    subagent_kind,
                    identity_headers,
                )
                .await;
                control.retire();
                // Deliver failures with the lane completion. A second timed
                // send on a full queue could otherwise silently lose the error.
                let _ = tx.send(Signal::Done(id, event_id, result.err())).await;
            });
        }
        idle.update(busy);
        let outbound = tokio::select! {
            _=cancel.cancelled()=>break,
            _=&mut revoked=>break,
            _=idle.elapsed()=>{
                let Some(deadline) = cache.pending_tool_deadline() else {break};
                // Long or unlimited native waits must not pin a dead socket indefinitely.
                idle.0 = Some(deadline.min(tokio::time::Instant::now() + SOCKET_IDLE));
                continue;
            },
            _=tasks.join_next(),if !tasks.is_empty()=>continue,
            signal=rx.recv()=>{
                match signal {
                    Some(Signal::Done(id, event_id, error))=>{
                        if let Some(event_id)=event_id {event_ids.completed.push_back(event_id);}
                        if let Some(lane)=lanes.get_mut(&id) {
                            lane.last_finished = Some(tokio::time::Instant::now());
                            if let Some((control,Some(response)))=lane.active.take() {
                                recent.1.push_back(response.clone());recent.0.insert(response,(id.clone(),control));
                                while recent.1.len()>128 {if let Some(old)=recent.1.pop_front(){recent.0.remove(&old);}}
                            }
                        }
                        let Some(error) = error else {continue};
                        let mut event=error_event(error);
                        if let Some(id)=id {event["stream_id"]=json!(id);}
                        Some(Message::Text(event.to_string().into()))
                    }
                    Some(Signal::Event(id,mut event))=>{
                        if event["type"]=="response.created" {if let Some(Lane{active:Some((_,response)),..})=lanes.get_mut(&id){*response=event["response"]["id"].as_str().map(str::to_owned);}}
                        if let Some(id)=id{event["stream_id"]=json!(id);}Some(Message::Text(event.to_string().into()))
                    },
                    None=>break,
                }
            },
            frame=socket.next()=>{
                let frame = match frame {
                    Some(Ok(frame)) => frame,
                    Some(Err(tokio_tungstenite::tungstenite::Error::Io(e))) => {
                        if let Some(error) = e.get_ref().and_then(|e| e.downcast_ref::<Error>()) {
                            let msg = Message::Text(error_event(error.clone()).to_string().into());
                            let _ = tokio::time::timeout(Duration::from_secs(5),socket.send(msg)).await;
                        }
                        break;
                    }
                    _ => break,
                };
                let text=match frame {Message::Text(text)=>text,Message::Ping(bytes)=>{
                    if !tokio::time::timeout(Duration::from_secs(5),socket.send(Message::Pong(bytes))).await.is_ok_and(|r|r.is_ok()){break;}continue;
                },Message::Pong(_)=>continue,Message::Close(_)=>break,_=>{
                    // Binary messages are rejected but still acquired a reservation.
                    drop(socket.get_mut().reader_mut().get_mut().decoder_mut().take_limit());
                    let message=Message::Text(error_event(super::invalid("Responses WebSocket 仅接受 JSON 文本消息。")).to_string().into());
                    if !tokio::time::timeout(Duration::from_secs(5),socket.send(message)).await.is_ok_and(|r|r.is_ok()){break;}continue;
                }};
                let limit = socket.get_mut().reader_mut().get_mut().decoder_mut().take_limit();
                let mut error_lane = None;
                let result=async {
                    let access=state.operations.authenticate_api_key(&key)?;
                    if access.key_id!=owner.key_id{return Err(Error::new("INVALID_API_KEY","连接的密钥身份已变化。"));}
                    let mut frame:Value=serde_json::from_str(&text).map_err(|_|super::invalid("WebSocket 消息必须是 JSON。"))?;
                    let lane=lane_id(&frame);
                    error_lane=lane.as_ref().ok().cloned().flatten();
                    if frame["type"]=="response.interrupt" {
                        if tasks.len()>=96 {return Err(Error::new("QUEUE_FULL","WebSocket 控制请求达到容量上限。"));}
                        let event=interrupt_event(&frame,&lanes,&recent);
                        let tx=tx.clone();
                        tasks.spawn(async move {let _=emit(&tx,&None,event.await).await;});
                        return Ok(None);
                    }
                    let id=lane?;
                    // Recheck new work on existing sockets. Interrupts remain available.
                    state.access.check_user_agent(client_agent.as_deref())?;
                    match frame["type"].as_str() {
                        Some("response.create")=>{
                            let replace = replaceable_lane(&lanes, &id)?;
                            let bytes=text.len();
                            if (queued_bytes != 0 && queued_bytes.saturating_add(bytes)>64*1024*1024) || lanes.values().map(|l|l.queue.len()).sum::<usize>()>=64 {return Err(Error::new("QUEUE_FULL","WebSocket 待处理请求达到容量上限。"));}
                            let event_id = frame["event_id"].as_str().map(|key| event_ids.reserve(key)).transpose()?;
                            if let Some(old) = replace {
                                cache.unpin_lane(&old);
                                lanes.remove(&Some(old));
                            }
                            // Charge each queued frame once. An empty queue can take a single large frame.
                            let lane = lanes.entry(id).or_default();
                            let immediate = lane.active.is_none() && lane.queue.is_empty();
                            let debug = crate::debug_capture::WebSocketRequest::received(&state.operations, text.into(), immediate);
                            queued_bytes += bytes;
                            lane.queue.push_back(Pending { event_id, frame, bytes, limit, debug });
                            Ok(None)
                        },
                        Some("response.steer")=>{
                            let (control,response)=lanes.get(&id).and_then(|l|l.active.as_ref()).ok_or_else(||Error::new("RESPONSE_NOT_ACTIVE","该 stream_id 没有进行中的响应。"))?;
                            if frame.get("response_id").is_some_and(|v|v.as_str().is_none_or(|id|response.as_deref()!=Some(id))){return Err(Error::new("RESPONSE_CHAIN_MISMATCH","追加输入的 response_id 不匹配。"));}
                            let bytes=if crate::attachments::references(&frame) {
                                state.files.resolve(&access,&mut frame,&limit)?;
                                crate::media::json_size(&frame)?
                            }else{text.len()};
                            steering.enqueue(control.clone(), id.clone(), frame["input"].take(), bytes,limit)?;Ok(None)
                        },
                        _=>Err(super::invalid("不支持的 Responses WebSocket 消息类型。")),
                    }
                }.await;
                match result {Ok(value)=>value,Err(error)=>{
                    let mut event=error_event(error);
                    if let Some(id)=error_lane {event["stream_id"]=json!(id);}
                    Some(Message::Text(event.to_string().into()))
                }}
            }
        };
        if let Some(message) = outbound {
            tokio::select! {
                _ = cancel.cancelled() => break,
                sent = tokio::time::timeout(CLIENT_WRITE_TIMEOUT, socket.send(message)) => {
                    if !matches!(sent, Ok(Ok(()))) { break; }
                }
            }
        }
    }
    cancel.cancel();
    tasks.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), socket.close(None)).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn native_event_channel_must_end_with_one_terminal_on_its_own_lane() {
        let cache = Store::default();
        let lane = Some("tools".to_owned());
        for kind in [
            None,
            Some("response.completed"),
            Some("response.failed"),
            Some("response.incomplete"),
            Some("error"),
        ] {
            let (tx, mut signals) = mpsc::channel(4);
            let (producer, events) = mpsc::channel(4);
            producer
                .send(json!({"type":"response.created","response":{"id":"resp_one"}}))
                .await
                .unwrap();
            if let Some(kind) = kind {
                producer
                    .send(json!({"type":kind,"code":"UPSTREAM_TIMEOUT","message":"timeout"}))
                    .await
                    .unwrap();
                producer
                    .send(json!({"type":"response.completed"}))
                    .await
                    .unwrap();
            }
            drop(producer);
            let result =
                forward_events(events, &cache, &tx, &lane, &CancellationToken::new()).await;
            assert!(
                matches!(signals.try_recv(), Ok(Signal::Event(id, v)) if id == lane && v["type"] == "response.created")
            );
            if let Some(kind) = kind {
                result.unwrap();
                let Signal::Event(id, event) = signals.try_recv().unwrap() else {
                    panic!()
                };
                assert_eq!(id, lane);
                assert_eq!(event["type"], kind);
                if kind == "error" {
                    assert_eq!(event["status"], 504);
                }
            } else {
                let error = error_event(result.unwrap_err());
                assert_eq!(error["code"], "UPSTREAM_INVALID_RESPONSE");
                assert_eq!(error["status"], 502);
            }
            assert!(signals.try_recv().is_err());
        }
    }

    #[test]
    fn only_idle_named_lanes_can_be_replaced() {
        let mut lanes = HashMap::from([(None, Lane::default())]);
        for i in 0..32 {
            let id = Some(i.to_string());
            assert_eq!(replaceable_lane(&lanes, &id).unwrap(), None);
            lanes.insert(
                id,
                Lane {
                    active: Some((Arc::new(Control::default()), None)),
                    ..Default::default()
                },
            );
        }
        let next = Some("next".into());
        assert!(replaceable_lane(&lanes, &next).is_err());
        assert_eq!(replaceable_lane(&lanes, &Some("2".into())).unwrap(), None);
        lanes.get_mut(&Some("7".into())).unwrap().active = None;
        assert_eq!(replaceable_lane(&lanes, &next).unwrap(), Some("7".into()));
    }

    #[test]
    fn event_window_never_evicts_inflight_ids_or_advances_on_duplicates() {
        let mut ids = EventIds::default();
        let slow = ids.reserve("slow").unwrap();
        for i in 1..EventIds::LIMIT {
            let id = ids.reserve(&i.to_string()).unwrap();
            ids.completed.push_back(id);
        }
        assert!(ids.reserve("1").is_err());
        assert!(ids.reserve(&"x".repeat(257)).is_err());
        assert!(ids.reserve("1").is_err());
        let next = ids.reserve("new").unwrap();
        assert_eq!(ids.seen.len(), EventIds::LIMIT);
        assert!(ids.reserve(&slow).is_err());
        assert!(ids.reserve(&next).is_err());
        assert!(ids.reserve("2").is_err());
        assert!(ids.reserve("1").is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn websocket_idle_timeout_pauses_during_work_and_restarts_after_delivery() {
        use futures_util::FutureExt;
        let mut idle = IdleDeadline::default();
        idle.update(false);
        tokio::time::advance(Duration::from_secs(58 * 60)).await;
        idle.update(true);
        tokio::time::advance(Duration::from_secs(8 * 60)).await;
        assert!(idle.elapsed().now_or_never().is_none());
        idle.update(false);
        tokio::time::advance(Duration::from_secs(3599)).await;
        idle.update(false);
        assert!(idle.elapsed().now_or_never().is_none());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(idle.elapsed().now_or_never().is_some());
    }

    #[tokio::test]
    async fn interrupts_are_scoped_idempotent_and_require_native_acknowledgement() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (client, peer) = tokio::io::duplex(8192);
        let (read, write) = tokio::io::split(client);
        let rpc = crate::rpc::Rpc::from_io(read, write);
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let task = tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(peer);
            let mut lines = BufReader::new(read).lines();
            while let Some(line) = lines.next_line().await.unwrap() {
                let v: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(v["method"], "turn/interrupt");
                assert_eq!(v["params"]["threadId"], "thread-one");
                observed.fetch_add(1, Ordering::SeqCst);
                write
                    .write_all(format!("{}\n", json!({"id":v["id"],"result":{}})).as_bytes())
                    .await
                    .unwrap();
            }
        });
        let control = Arc::new(Control::default());
        control.activate(&rpc, "thread-one", "turn-one");
        let mut lanes = HashMap::new();
        lanes.insert(
            Some("one".into()),
            Lane {
                last_finished: None,
                queue: VecDeque::new(),
                active: Some((control.clone(), Some("resp-one".into()))),
            },
        );
        let recent = Recent::default();
        for frame in [
            json!({"type":"response.interrupt","response_id":"other","mode":"discard_partial_items"}),
            json!({"type":"response.interrupt","response_id":"resp-one","stream_id":"other","mode":"discard_partial_items"}),
            json!({"type":"response.interrupt","response_id":"resp-one","mode":"unknown"}),
        ] {
            assert_eq!(
                interrupt_event(&frame, &lanes, &recent).await["type"],
                "response.interrupt.failed"
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let frame = json!({"type":"response.interrupt","response_id":"resp-one","mode":"discard_partial_items"});
        for _ in 0..2 {
            let result = interrupt_event(&frame, &lanes, &recent).await;
            assert_eq!(result["type"], "response.interrupt.accepted");
            assert_eq!(result["stream_id"], "one");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        control.finish();
        let recent = (
            HashMap::from([("resp-one".into(), (Some("one".into()), control))]),
            VecDeque::new(),
        );
        assert_eq!(
            interrupt_event(&frame, &HashMap::new(), &recent).await["type"],
            "response.interrupt.accepted"
        );
        rpc.close();
        task.abort();
    }
    #[test]
    fn stream_names_and_error_codes_follow_the_wire_protocol() {
        assert_eq!(lane_id(&json!({})).unwrap(), None);
        assert_eq!(
            lane_id(&json!({"stream_id":"a.b-1"})).unwrap(),
            Some("a.b-1".into())
        );
        for id in [json!(""), json!(null), json!("a b"), json!(1)] {
            assert!(lane_id(&json!({"stream_id":id})).is_err());
        }
        assert_eq!(
            error_event(Error::new("RESPONSE_NOT_FOUND", "missing"))["error"]["code"],
            "previous_response_not_found"
        );
        for (code, status, kind) in [
            ("REQUEST_MEMORY_PRESSURE", 503, "server_error"),
            ("PAYLOAD_TOO_LARGE", 413, "invalid_request_error"),
            ("QUEUE_TIMEOUT", 504, "server_error"),
        ] {
            let event = error_event(Error::new(code, "failed"));
            assert_eq!(event["status"], status);
            assert_eq!(event["error"]["type"], kind);
            assert_eq!(event["error"]["code"], code);
            assert_eq!(event["code"], code);
        }
        for (code, status) in [
            ("INVALID_INPUT", 400),
            ("RESPONSE_NOT_FOUND", 404),
            ("UPSTREAM_REQUEST_REJECTED", 502),
            ("UPSTREAM_RATE_LIMITED", 429),
            ("UPSTREAM_TIMEOUT", 504),
        ] {
            assert_eq!(error_event(Error::new(code, "failed"))["status"], status);
        }
    }
}

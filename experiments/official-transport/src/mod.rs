//! In-process Codex transport below admission, above the existing delivery pump.
pub(in crate::profiles) mod account;
pub(crate) mod cloud;
mod identity;
mod images;
mod standalone;
mod steer;
pub(in crate::profiles) use standalone::{
    Endpoint, dispatch, project_compaction, remember_compaction, repair_compaction, settings_for,
    summary_digest,
};
pub(in crate::profiles) use wire::CompactBody;
mod media;
mod plan;
mod pool;
mod protocol;
mod video;
mod websocket;
mod wire;
pub(in crate::profiles) use images::image;
pub(in crate::profiles) use pool::Pool;
mod user_agent;

use super::{Binding, Profiles};
use crate::profiles::transport::Settings;
use crate::{
    error::{Error, Result},
    execution::ExecutionOutcome,
    inference::RequestJob,
    oauth,
    operations::{Feature, Operations},
    provider::Provider,
    responses::Request,
    streaming::StreamSummary,
};
use codex_client::{EncodedJsonBody, HttpTransport, RequestBody, ReqwestTransport, TransportError};
use futures_util::StreamExt;
use reqwest::{
    Method,
    header::{ACCEPT, AUTHORIZATION, HeaderValue, USER_AGENT},
};
use serde_json::Value;
use std::{sync::Arc, time::Duration};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const ORIGIN: &str = "https://chatgpt.com/backend-api";
#[cfg(test)]
const ENDPOINT: &str = "https://chatgpt.com/backend-api/codex/responses";
const TIMEOUT: Duration = Duration::from_secs(1800);

impl crate::admin::AdminState {
    pub(crate) fn start_official_transport(&self) {
        Pool::maintain(self);
        self.start_official_ua(self.profiles.root.join("official-transport-ua.json"));
    }
}

// None means this account is assigned to A. A validation error on a B
// account must never be interpreted as permission to start an app-server.
pub(in crate::profiles) async fn selected(
    profiles: &Profiles,
    job: &RequestJob,
    ops: &Operations,
    request: &Request,
    history: &[Value],
) -> Result<Option<Arc<Settings>>> {
    let settings = if job.provider.is_siwc() {
        profiles.official_settings(job.account)
    } else {
        settings_for(profiles, job).await?
    };
    let Some(settings) = settings else {
        return Ok(None);
    };
    if job.provider.is_siwc() {
        profiles.require_private_siwc()?;
        plan::validate(request, history)?;
    } else if !supported(&job.provider, request, history) {
        return Err(Error::new(
            "INVALID_INPUT",
            "B 方案不支持该请求的工具、历史或访问参数，未发送请求。",
        ));
    }
    if !catalog_allows(ops, job, request) {
        return Err(Error::new(
            "CAPABILITY_UNAVAILABLE",
            "B 方案的模型目录未确认该服务等级或推理强度。",
        ));
    }
    for (kind, feature) in [
        ("input_audio", Feature::AudioInput),
        ("input_image", Feature::ImageInput),
    ] {
        if crate::media::history_has(history, kind) {
            let known = ops.transport_modality(job.account, &job.provider, &job.model, feature);
            if known == Some(false) || (feature == Feature::AudioInput && known.is_none()) {
                return Err(Error::new(
                    "CAPABILITY_UNAVAILABLE",
                    &format!("B 方案的模型目录未确认{}。", feature.label()),
                ));
            }
        }
    }
    let mut matcher = crate::responses::reuse::Matcher::new(&job.access, request, history);
    if profiles
        .continuations
        .find(job.account, &mut matcher, |_, _| Ok(true))?
        .is_some()
    {
        return Err(Error::new(
            "RESPONSE_CHAIN_MISMATCH",
            "工具回调属于先前的原生会话，B 方案无法接管，请重新开始会话。",
        ));
    }
    Ok(Some(settings))
}

fn eligible(provider: &Provider) -> bool {
    provider.id == "openai"
        && provider.is_chatgpt_account()
        && provider.base_url == ORIGIN
        && provider.auth.starts_with("native-chatgpt:")
        && provider.mcp_servers.is_empty()
        && provider.forward_headers.is_empty()
        && provider.required_headers.is_empty()
}

fn catalog_allows(ops: &Operations, job: &RequestJob, request: &Request) -> bool {
    let ultra = request.service_tier.as_deref() == Some("ultrafast");
    let extension = request.reasoning["effort"]
        .as_str()
        .filter(|e| !crate::responses::standard_effort(e));
    (!ultra && extension.is_none())
        || ops.transport_model_options(job.account, &job.provider, &job.model, ultra, extension)
}

fn supported(provider: &Provider, request: &Request, history: &[Value]) -> bool {
    eligible(provider) && !request.compact && supported_input(request, history)
}

fn supported_input(request: &Request, history: &[Value]) -> bool {
    request.cyber_access_program.is_none()
        && wire::client_catalog(&request.tools)
        && (request.tool_choice == "auto"
            || !history.iter().any(|i| i["type"] == "tool_search_output"))
        && video::compatible(request, history)
        && history
            .iter()
            .any(|i| request.omitted.keep(i) && wire::has_input(std::slice::from_ref(i)))
        && history.iter().all(wire::supported)
}

fn verify(provider: &Provider, credential: &oauth::Credential, binding: &Binding) -> Result<()> {
    // Match read_route_with_config, including re-imports of the same identity.
    if !matches!(binding.mode.as_str(), "managed" | "external")
        || binding.generation.is_empty()
        || provider.auth
            != format!(
                "{}:{}:{}:{}",
                oauth::AUTH,
                oauth::fingerprint(&credential.identity),
                binding.mode,
                binding.generation
            )
    {
        return Err(Error::new(
            "OAUTH_IDENTITY_CHANGED",
            "独立账户身份已改变，请重新启用账户。",
        ));
    }
    if credential
        .identity
        .expires_at
        .is_none_or(|t| t <= crate::now_ms() / 1000 + 60)
    {
        return Err(Error::new(
            "OAUTH_TOKEN_EXPIRED",
            "实验传输需要有效的访问令牌，请刷新账户。",
        ));
    }
    Ok(())
}

async fn credentials(profiles: &Profiles, job: &RequestJob) -> Result<oauth::Credential> {
    account::credential(profiles, job.account, Some(&job.provider)).await
}

fn client(proxy: &crate::app_server_proxy::ResolvedProxy) -> Result<reqwest::Client> {
    let builder = proxy
        .negotiating_client_builder()?
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never());
    #[cfg(target_os = "macos")]
    let builder = builder.use_native_tls();
    codex_client::build_reqwest_client_with_custom_ca(builder)
        .map_err(|_| Error::new("PROVIDER_CONFIG", "无法创建实验传输的 TLS 客户端。"))
}

fn upstream_error(error: TransportError) -> Error {
    match error {
        TransportError::Http {
            status, headers, ..
        } => {
            let mut e = crate::upstream::status_error(status);
            e.retry_after = headers.as_ref().and_then(crate::upstream::retry_after);
            e
        }
        TransportError::Timeout => timeout(),
        TransportError::ResponseTooLarge { .. } => {
            Error::new("PAYLOAD_TOO_LARGE", "上游响应超过 64 MiB。")
        }
        _ => Error::new("UPSTREAM_CONNECTION_FAILED", "上游传输失败，请求未重放。"),
    }
}
fn timeout() -> Error {
    Error::new("UPSTREAM_TIMEOUT", "上游响应超时，请求未重放。")
}
fn invalid() -> Error {
    Error::new(
        "UPSTREAM_INVALID_RESPONSE",
        "上游未返回完整的 Responses 事件流。",
    )
}

struct Events<'a> {
    request: &'a Request,
    started: u64,
    first: Option<u64>,
    items: Vec<Value>,
    response_id: Option<String>,
    video: Option<video::Calls>,
}
impl<'a> Events<'a> {
    fn new(request: &'a Request) -> Self {
        Self {
            request,
            started: crate::now_ms(),
            first: None,
            items: vec![],
            response_id: None,
            video: video::Calls::for_request(request),
        }
    }
    async fn forward(&mut self, outgoing: &mpsc::Sender<Value>, mut event: Value) -> Result<()> {
        if let Some(video) = &mut self.video
            && let Some(added) = video.sequence(&mut event)
        {
            deliver(outgoing, added).await?;
        }
        deliver(outgoing, event).await
    }
    fn observe(&mut self, event: &mut Value, observed: &mut Option<StreamSummary>) -> Result<bool> {
        // Transport metadata and account-level headers do not belong to downstream clients.
        let map = event.as_object_mut().ok_or_else(invalid)?;
        for key in [
            "headers",
            "client_metadata",
            "prompt_cache_key",
            identity::TURN_STATE,
        ] {
            map.remove(key);
            if let Some(response) = map.get_mut("response").and_then(Value::as_object_mut) {
                response.remove(key);
            }
        }
        let kind = event["type"].as_str().ok_or_else(invalid)?;
        if kind != "error" && !kind.starts_with("response.") {
            return Ok(false);
        }
        if let Some(id) = event["response"]["id"]
            .as_str()
            .or_else(|| event["response_id"].as_str())
        {
            if id.is_empty()
                || id.len() > 512
                || self.response_id.as_ref().is_some_and(|known| known != id)
            {
                return Err(invalid());
            }
            self.response_id.get_or_insert_with(|| id.to_owned());
        }
        if let Some(video) = &mut self.video
            && !video.project(self.request, event)?
        {
            return Ok(false);
        }
        let kind = event["type"].as_str().ok_or_else(invalid)?;
        if kind.ends_with(".delta") || kind == "response.image_generation_call.partial_image" {
            self.first.get_or_insert_with(crate::now_ms);
        }
        match kind {
            "response.metadata" => return Ok(false),
            "error" | "response.failed" | "response.cancelled" => {
                return Err(crate::upstream::response_error(
                    reqwest::StatusCode::OK,
                    event,
                ));
            }
            "response.output_item.done" => {
                if !event["item"].is_object() {
                    return Err(invalid());
                }
                wire::validate_hosted(&event["item"])?;
                self.items.push(event["item"].clone());
            }
            "response.completed" | "response.incomplete" => {
                let incomplete = kind == "response.incomplete";
                let value = &mut event["response"];
                if !value.is_object()
                    || !value["error"].is_null()
                    || !value["id"].is_string()
                    || (!value["output"].is_null() && !value["output"].is_array())
                {
                    return Err(invalid());
                }
                if !incomplete {
                    // An item delivered in both output_item.done and completed
                    // has already passed full image decoding. Never trust an ID
                    // alone when the terminal carries different bytes.
                    for (index, item) in
                        value["output"].as_array().into_iter().flatten().enumerate()
                    {
                        if item["type"] != "image_generation_call"
                            || self.items.get(index) != Some(item)
                        {
                            wire::validate_hosted(item)?;
                        }
                    }
                }
                if value["output"].as_array().is_none_or(Vec::is_empty) {
                    value["output"] = Value::Array(std::mem::take(&mut self.items));
                }
                let mut summary = crate::upstream::summary(value, self.first);
                summary.model_started_at = Some(self.started);
                // A connection-local continuation rechecks the model even if the upstream
                // terminal omitted it. Keep actual upstream reporting in the usage summary.
                if value["model"].is_null() {
                    value["model"] = Value::String(self.request.model.clone());
                }
                if incomplete {
                    summary.outcome = "incomplete".into();
                }
                // Preserve observed usage even if the delivery pump is closed or blocked.
                *observed = Some(summary);
            }
            _ => (),
        };
        Ok(true)
    }
}
async fn deliver(outgoing: &mpsc::Sender<Value>, event: Value) -> Result<()> {
    tokio::time::timeout(crate::streaming::CLIENT_WRITE_TIMEOUT, outgoing.send(event))
        .await
        .map_err(|_| Error::new("STREAM_BACKPRESSURE", "下游读取过慢。"))?
        .map_err(|_| Error::new("STREAM_CONSUMER_CLOSED", "下游已断开。"))?;
    Ok(())
}
async fn stream(
    transport: &impl HttpTransport,
    req: codex_client::Request,
    request: &Request,
    outgoing: &mpsc::Sender<Value>,
    observed: &mut Option<StreamSummary>,
) -> Result<()> {
    stream_with_quota(transport, req, request, outgoing, observed, None).await
}
async fn stream_with_quota(
    transport: &impl HttpTransport,
    req: codex_client::Request,
    request: &Request,
    outgoing: &mpsc::Sender<Value>,
    observed: &mut Option<StreamSummary>,
    plan: Option<(&Operations, Uuid, &Provider)>,
) -> Result<()> {
    let mut events = Events::new(request);
    let mut response = transport.stream(req).await.map_err(upstream_error)?;
    if !response
        .headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| crate::http_media::is_type(s, "text/event-stream"))
    {
        return Err(invalid());
    }
    if let Some((ops, id, provider)) = plan {
        crate::profiles::siwc::quota::observe(ops, id, provider, &response.headers);
    }
    let mut parser = crate::upstream::dispatch::Events::responses();
    while let Some(chunk) = response.bytes.next().await {
        for mut event in parser.push(&chunk.map_err(upstream_error)?)? {
            if let Some((ops, id, provider)) = plan {
                if event["type"] == "codex.rate_limits" {
                    plan::observe_event(ops, id, provider, &event);
                    continue;
                }
                if matches!(
                    event["type"].as_str(),
                    Some("error" | "response.failed" | "response.cancelled")
                ) && let Some(error) = crate::profiles::siwc::usage_error(&event)
                {
                    return Err(error);
                }
            }
            if !events.observe(&mut event, observed)? {
                continue;
            }
            events.forward(outgoing, event).await?;
            if observed.is_some() {
                return Ok(());
            }
        }
    }
    Err(invalid())
}

#[allow(clippy::too_many_arguments)]
pub(in crate::profiles) async fn execute(
    profiles: &Profiles,
    job: &RequestJob,
    ops: &Operations,
    request: &Request,
    history: &[Value],
    outgoing: mpsc::Sender<Value>,
    cancel: CancellationToken,
    settings: Arc<Settings>,
) -> ExecutionOutcome {
    let mut observed = None;
    let result = {
        let work = async {
            if job.provider.is_siwc() {
                return plan::execute(
                    profiles,
                    job,
                    ops,
                    request,
                    history,
                    &outgoing,
                    &cancel,
                    &mut observed,
                )
                .await;
            }
            let credential = credentials(profiles, job).await?;
            let proxy = profiles.account_proxy(job.account).resolved().await?;
            let mode = settings.mode;
            let ua = user_agent::get(profiles, &settings).await?;
            let route = pool::Route::new(job, &proxy, &credential, &ua)?;
            let pool = &profiles.official_pool;
            let install =
                identity::installation(&profiles.root.join(job.account.to_string())).await?;
            if cancel.is_cancelled() {
                return Err(Error::new("REQUEST_CANCELLED", "请求已取消。"));
            }
            let adopted = request
                .official_identity
                .filter(|i| {
                    i.reusable && i.own.is_some() && !i.scoped_fork && request.omitted.is_empty()
                })
                .and_then(|_| summary_digest(history))
                .and_then(|digest| standalone::scoped_summary(job, digest));
            let mut turn =
                pool.identities
                    .begin(&route, install, request.official_identity, adopted);
            let api = protocol::endpoint(&credential, ua, &turn)?;
            drop(credential);
            let request = request.with_history(history)?;
            let mut options = protocol::Options::new(&request);
            options.replay_search(history);
            if options.tools.iter().any(|t| t["type"] == "web_search")
                && let Some(settings) = &profiles.proxy_settings
                && let Some(location) = settings.resolve_location(job.account, false).await
            {
                location.align_search_tools(options.tools.to_mut());
            }
            let authorize = || {
                if cancel.is_cancelled() {
                    return Err(Error::new("REQUEST_CANCELLED", "请求已取消。"));
                }
                job.revalidate(ops)?;
                request.native_observation.check()
            };
            // Match the complete, unmodified transcript before preparing a delta.
            // A fresh socket or HTTP fallback always gets the complete input.
            let active = steer::Turn {
                job,
                ops,
                request: &request,
                history,
                outgoing: &outgoing,
                cancel: &cancel,
                api: &api,
                options: &options,
            };
            let session = if mode != websocket::Mode::Sse && request.omitted.is_empty() {
                pool::Session::new(&request, &options, &turn)?
            } else {
                None
            };
            authorize()?;
            let cached = pool.take(&route, session.as_ref(), request.previous.as_deref());
            let mut resumed = websocket::resume(cached, history)?;
            let (mut prepared, mut usage) = media::prepare(
                history,
                &request.model,
                turn.thread(),
                &cancel,
                resumed.as_ref().map(|(_, cursor)| cursor),
            )
            .await?;
            if mode != websocket::Mode::Sse {
                // The socket could have closed while waiting for a media slot.
                // Discard the delta before opening a new connection. No frame
                // has been sent yet and no turn state has been adopted.
                if resumed
                    .as_mut()
                    .is_some_and(|(socket, _)| !websocket::idle(socket))
                {
                    resumed = None;
                    drop(prepared);
                    (prepared, usage) =
                        media::prepare(history, &request.model, turn.thread(), &cancel, None)
                            .await?;
                }
                authorize()?;
                ops.record_upstream_transport(job.request_id, "ws")?;
                let connection = match resumed {
                    Some((socket, cursor)) => {
                        turn.resume(&cursor.turn, &history[cursor.end..]);
                        Some((socket, Some(cursor.id)))
                    }
                    None => websocket::connect(&api, &proxy, mode, &mut turn)
                        .await?
                        .map(|socket| (socket, None)),
                };
                if let Some((mut socket, previous)) = connection {
                    authorize()?;
                    let next = active
                        .run(
                            steer::Link::Socket(&mut socket),
                            &prepared,
                            previous.as_deref(),
                            &mut turn,
                            usage,
                            &mut observed,
                        )
                        .await?;
                    if let (Some(session), Some(mut next)) = (session, next) {
                        authorize()?;
                        next.media = usage;
                        pool.put(route, session, next, socket, &cancel);
                    }
                    return Ok(());
                }
            }
            let client = pool.http(route, &proxy, &cancel)?;
            let transport = ReqwestTransport::new(client).without_request_logging();
            authorize()?;
            ops.record_upstream_transport(job.request_id, "sse")?;
            if request.can_steer() {
                active
                    .run(
                        steer::Link::Http(&transport),
                        &prepared,
                        None,
                        &mut turn,
                        usage,
                        &mut observed,
                    )
                    .await
                    .map(|_| ())
            } else {
                let req = options.post(&api, &prepared, &turn)?;
                authorize()?;
                stream(&transport, req, &request, &outgoing, &mut observed).await
            }
        };
        let mut checks = tokio::time::interval(Duration::from_secs(1));
        let deadline = tokio::time::sleep(TIMEOUT);
        tokio::pin!(work, deadline);
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break Err(Error::new("REQUEST_CANCELLED", "请求已取消。")),
                _ = &mut deadline => break Err(timeout()),
                _ = checks.tick() => {
                    if job.provider.is_siwc() && let Err(e) = profiles.require_private_siwc() { break Err(e); }
                    if let Err(e) = job.revalidate(ops) { break Err(e); }
                },
                result = &mut work => break result,
            }
        }
    };
    match observed {
        Some(mut summary) if summary.outcome == "failed" => {
            if let Err(e) = result {
                summary.error_code = Some(e.code);
                summary.error_message = Some(e.message);
            }
            ExecutionOutcome {
                model: Ok(summary),
                cleanup_error: None,
            }
        }
        Some(summary) => ExecutionOutcome {
            model: Ok(summary),
            cleanup_error: result.err(),
        },
        None => ExecutionOutcome::failed(result.err().unwrap_or_else(invalid)),
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod tests_accounts;
#[cfg(test)]
mod tests_desktop;
#[cfg(test)]
mod tests_features;
#[cfg(test)]
mod tests_media;
#[cfg(test)]
mod tests_steer;

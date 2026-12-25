//! In-process Codex transport below admission, above the existing delivery pump.
mod identity;
mod pool;
mod protocol;
mod websocket;
mod wire;
pub(in crate::profiles) use pool::Pool;
mod user_agent;

use super::{Binding, Profiles};
use crate::profiles::transport::Settings;
use crate::{
    error::{Error, Result},
    execution::ExecutionOutcome,
    inference::RequestJob,
    oauth,
    operations::Operations,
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

pub(in crate::profiles) async fn selected(
    profiles: &Profiles,
    job: &RequestJob,
    request: &Request,
    history: &[Value],
) -> Option<Arc<Settings>> {
    // Snapshot once. A concurrent edit only affects subsequently dispatched requests.
    let config = profiles.transport.settings.borrow().clone();
    if !config.enabled
        || !config.account_ids.contains(&job.account)
        || !supported(&job.provider, request, history)
    {
        return None;
    }
    // An existing native callback must be delivered to its owning thread.
    let mut matcher = crate::responses::reuse::Matcher::new(&job.access, request, history);
    if !matches!(
        profiles
            .continuations
            .find(job.account, &mut matcher, |_, _| Ok(true)),
        Ok(None)
    ) {
        return None;
    }
    matches!(profiles.credential_source(job.account).await, Ok(Some(mode)) if matches!(mode.as_str(), "managed" | "external")).then_some(config)
}

fn supported(provider: &Provider, request: &Request, history: &[Value]) -> bool {
    provider.id == "openai"
        && provider.is_chatgpt_account()
        && provider.base_url == ORIGIN
        && provider.auth.starts_with("native-chatgpt:")
        && provider.mcp_servers.is_empty()
        && provider.forward_headers.is_empty()
        && provider.required_headers.is_empty()
        && !request.compact
        // Cross-account history can contain encrypted reasoning owned by a
        // different route. Only the native projection applies these omissions.
        && request.omitted.is_empty()
        && request.cyber_access_program.is_none()
        // These options require the live worker's model/list check.
        && request.service_tier.as_deref() != Some("ultrafast")
        && request.reasoning["effort"].as_str().is_none_or(crate::responses::standard_effort)
        && request.required_features(history).is_ok_and(|features| {
            features
                .iter()
                .all(|f| *f == crate::operations::Feature::NamespacedTools)
        })
        && wire::client_catalog(&request.tools)
        && wire::has_input(history)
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

struct Events {
    started: u64,
    first: Option<u64>,
    items: Vec<Value>,
    response_id: Option<String>,
}
impl Default for Events {
    fn default() -> Self {
        Self {
            started: crate::now_ms(),
            first: None,
            items: vec![],
            response_id: None,
        }
    }
}
impl Events {
    fn observe(
        &mut self,
        model: &str,
        event: &mut Value,
        observed: &mut Option<StreamSummary>,
    ) -> Result<bool> {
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
        if kind.ends_with(".delta") {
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
                if value["output"].as_array().is_none_or(Vec::is_empty) {
                    value["output"] = Value::Array(std::mem::take(&mut self.items));
                }
                let mut summary = crate::upstream::summary(value, self.first);
                summary.model_started_at = Some(self.started);
                // A connection-local continuation rechecks the model even if the upstream
                // terminal omitted it. Keep actual upstream reporting in the usage summary.
                if value["model"].is_null() {
                    value["model"] = Value::String(model.to_owned());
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
    model: &str,
    outgoing: &mpsc::Sender<Value>,
    observed: &mut Option<StreamSummary>,
) -> Result<()> {
    let mut events = Events::default();
    let mut response = transport.stream(req).await.map_err(upstream_error)?;
    if !response
        .headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| crate::http_media::is_type(s, "text/event-stream"))
    {
        return Err(invalid());
    }
    let mut parser = crate::upstream::dispatch::Events::responses();
    while let Some(chunk) = response.bytes.next().await {
        for mut event in parser.push(&chunk.map_err(upstream_error)?)? {
            if !events.observe(model, &mut event, observed)? {
                continue;
            }
            deliver(outgoing, event).await?;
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
            let document = profiles
                .export_credentials(job.account)
                .await?
                .ok_or_else(|| Error::new("OAUTH_NOT_SIGNED_IN", "实验传输需要独立账户凭据。"))?;
            let credential = oauth::parse(&document)?;
            drop(document);
            let binding = profiles
                .binding(job.account)
                .await?
                .ok_or_else(|| Error::new("OAUTH_BINDING", "账户绑定不存在。"))?;
            verify(&job.provider, &credential, &binding)?;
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
            let mut turn = pool
                .identities
                .begin(&route, install, request.official_identity);
            let api = protocol::endpoint(&credential, ua, &turn)?;
            drop(credential);
            let request = request.with_history(history)?;
            let options = protocol::Options::new(&request);
            let authorize = || {
                if cancel.is_cancelled() {
                    return Err(Error::new("REQUEST_CANCELLED", "请求已取消。"));
                }
                job.revalidate(ops)?;
                request.native_observation.check()
            };
            if mode != websocket::Mode::Sse {
                let session = pool::Session::new(&request, &options, &turn)?;
                let cached = pool.take(&route, session.as_ref(), request.previous.as_deref());
                authorize()?;
                ops.record_upstream_transport(job.request_id, "ws")?;
                if let Some((mut socket, cursor)) =
                    websocket::prepare(cached, &api, &proxy, mode, history, &mut turn).await?
                {
                    let offset = cursor.as_ref().map_or(0, |c| c.end);
                    let frame = options.frame(
                        &api,
                        &history[offset..],
                        cursor.as_ref().map(|c| c.id.as_str()),
                        &turn,
                    )?;
                    authorize()?;
                    let next = websocket::run(
                        &mut socket,
                        frame,
                        &mut turn,
                        &job.model,
                        history,
                        &outgoing,
                        &mut observed,
                    )
                    .await?;
                    if let (Some(session), Some(next)) = (session, next) {
                        authorize()?;
                        pool.put(route, session, next, socket, &cancel);
                    }
                    return Ok(());
                }
            }
            let req = options.post(&api, history, &turn)?;
            let client = pool.http(route, &proxy, &cancel)?;
            let transport = ReqwestTransport::new(client).without_request_logging();
            authorize()?;
            ops.record_upstream_transport(job.request_id, "sse")?;
            stream(&transport, req, &job.model, &outgoing, &mut observed).await
        };
        let mut checks = tokio::time::interval(Duration::from_secs(1));
        let deadline = tokio::time::sleep(TIMEOUT);
        tokio::pin!(work, deadline);
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break Err(Error::new("REQUEST_CANCELLED", "请求已取消。")),
                _ = &mut deadline => break Err(timeout()),
                _ = checks.tick() => if let Err(e) = job.revalidate(ops) { break Err(e) },
                result = &mut work => break result,
            }
        }
    };
    match observed {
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
mod tests_desktop;

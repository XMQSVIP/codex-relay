//! In-process Codex HTTP transport, below admission and above the existing delivery pump.
mod user_agent;

use super::{Binding, Profiles};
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
use serde_json::{Value, json};
use std::{sync::OnceLock, time::Duration};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const ORIGIN: &str = "https://chatgpt.com/backend-api";
const ENDPOINT: &str = "https://chatgpt.com/backend-api/codex/responses";
const TIMEOUT: Duration = Duration::from_secs(1800);

fn accounts(value: &str) -> Vec<Uuid> {
    value
        .split(',')
        .map(|v| v.trim().parse())
        .collect::<std::result::Result<_, _>>()
        .unwrap_or_default()
}

static ENABLED: OnceLock<Vec<Uuid>> = OnceLock::new();

fn enabled_accounts() -> &'static [Uuid] {
    ENABLED.get_or_init(|| {
        accounts(&std::env::var("BRIDGE_OFFICIAL_TRANSPORT_ACCOUNTS").unwrap_or_default())
    })
}

pub(in crate::profiles) async fn selected(
    profiles: &Profiles,
    job: &RequestJob,
    request: &Request,
    history: &[Value],
) -> bool {
    if !enabled_accounts().contains(&job.account) || !supported(&job.provider, request, history) {
        return false;
    }
    // An existing native callback must be delivered to its owning thread.
    let mut matcher = crate::responses::reuse::Matcher::new(&job.access, request, history);
    if !matches!(
        profiles
            .continuations
            .find(job.account, &mut matcher, |_, _| Ok(true)),
        Ok(None)
    ) {
        return false;
    }
    matches!(profiles.credential_source(job.account).await, Ok(Some(mode)) if matches!(mode.as_str(), "managed" | "external"))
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
        && request.cyber_access_program.is_none()
        && request
            .required_features(history)
            .is_ok_and(|v| v.is_empty())
        && request
            .tools
            .iter()
            .all(|t| matches!(t["type"].as_str(), Some("function" | "custom")))
        && history.iter().all(|i| {
            i["execution"] != "server"
                && matches!(
                    i["type"].as_str(),
                    Some(
                        "message"
                            | "function_call"
                            | "function_call_output"
                            | "custom_tool_call"
                            | "custom_tool_call_output"
                            | "reasoning"
                    )
                )
        })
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

fn wire(
    request: &Request,
    history: &[Value],
    credential: &oauth::Credential,
    ua: HeaderValue,
) -> Result<codex_client::Request> {
    let request = request.with_history(history)?;
    let mut payload = json!({
        "model": request.model, "input":history, "stream":true, "store":false,
        "instructions":request.instructions.as_deref().unwrap_or_default(),
        "tools": request.tools, "tool_choice":request.tool_choice,
        "parallel_tool_calls":request.parallel_tool_calls.unwrap_or(true),
        "include":["reasoning.encrypted_content"]
    });
    for (key, value) in [("reasoning", request.reasoning), ("text", request.text)] {
        if value.as_object().is_some_and(|v| !v.is_empty()) {
            payload[key] = value;
        }
    }
    if let Some(tier) = request.service_tier {
        payload["service_tier"] = json!(tier);
    }
    let mut encoded = EncodedJsonBody::encode(&payload)?;
    encoded.omit_from_logs();
    let mut req = codex_client::Request::new(Method::POST, ENDPOINT.into());
    req.headers.insert(USER_AGENT, ua);
    req.body = Some(RequestBody::EncodedJson(encoded));
    req.timeout = Some(TIMEOUT);
    req.response_body_limit_bytes = Some(64 * 1024 * 1024);
    let invalid = |_| Error::new("OAUTH_CREDENTIAL_INVALID", "无法构造账户认证信息。");
    let mut bearer =
        HeaderValue::from_str(&format!("Bearer {}", credential.access_token)).map_err(invalid)?;
    bearer.set_sensitive(true);
    req.headers.insert(AUTHORIZATION, bearer);
    req.headers.insert(
        "chatgpt-account-id",
        HeaderValue::from_str(&credential.identity.account_id).map_err(invalid)?,
    );
    req.headers
        .insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
    Ok(req)
}

fn client(proxy: &crate::app_server_proxy::ResolvedProxy) -> Result<reqwest::Client> {
    let builder = proxy
        .negotiating_client_builder()?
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

async fn stream(
    transport: &impl HttpTransport,
    req: codex_client::Request,
    outgoing: &mpsc::Sender<Value>,
    observed: &mut Option<StreamSummary>,
) -> Result<()> {
    let started = crate::now_ms();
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
    let mut items = Vec::new();
    let mut first = None;
    while let Some(chunk) = response.bytes.next().await {
        for mut event in parser.push(&chunk.map_err(upstream_error)?)? {
            let kind = event["type"].as_str().ok_or_else(invalid)?;
            if kind.ends_with(".delta") {
                first.get_or_insert_with(crate::now_ms);
            }
            match kind {
                "error" | "response.failed" | "response.cancelled" => {
                    return Err(crate::upstream::response_error(response.status, &event));
                }
                "response.output_item.done" => {
                    if !event["item"].is_object() {
                        return Err(invalid());
                    }
                    items.push(event["item"].clone());
                }
                "response.completed" | "response.incomplete" => {
                    let incomplete = kind == "response.incomplete";
                    let value = &mut event["response"];
                    if !value.is_object()
                        || !value["error"].is_null()
                        || value["id"].as_str().is_none_or(str::is_empty)
                        || (!value["output"].is_null() && !value["output"].is_array())
                    {
                        return Err(invalid());
                    }
                    if value["output"].as_array().is_none_or(Vec::is_empty) {
                        value["output"] = Value::Array(std::mem::take(&mut items));
                    }
                    let mut summary = crate::upstream::summary(value, first);
                    summary.model_started_at = Some(started);
                    if incomplete {
                        summary.outcome = "incomplete".into();
                    }
                    // Preserve observed usage even if the delivery pump is closed or blocked.
                    *observed = Some(summary);
                }
                _ => (),
            };
            tokio::time::timeout(crate::streaming::CLIENT_WRITE_TIMEOUT, outgoing.send(event))
                .await
                .map_err(|_| Error::new("STREAM_BACKPRESSURE", "下游读取过慢。"))?
                .map_err(|_| Error::new("STREAM_CONSUMER_CLOSED", "下游已断开。"))?;
            if observed.is_some() {
                return Ok(());
            }
        }
    }
    Err(invalid())
}

pub(in crate::profiles) async fn execute(
    profiles: &Profiles,
    job: &RequestJob,
    ops: &Operations,
    request: &Request,
    history: &[Value],
    outgoing: mpsc::Sender<Value>,
    cancel: CancellationToken,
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
            let client = client(&proxy)?;
            let ua = user_agent::get().await?;
            let req = wire(request, history, &credential, ua)?;
            #[cfg(test)]
            let req = tests::loopback(req);
            drop(credential);
            let transport = ReqwestTransport::new(client).without_request_logging();
            job.revalidate(ops)?;
            request.native_observation.check()?;
            ops.record_upstream_transport(job.request_id, "sse")?;
            stream(&transport, req, &outgoing, &mut observed).await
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

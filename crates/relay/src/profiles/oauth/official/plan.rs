//! In-process SIWC. Use the same official HTTP transport and delivery pump,
//! but never a Codex session, account header, desktop UA or private URL.
use super::*;
use crate::{
    operations::NativeCapabilities,
    profiles::{
        compaction,
        siwc::{self, Access},
    },
};
use serde_json::json;

pub(super) fn observe_event(ops: &Operations, id: Uuid, provider: &Provider, event: &Value) {
    if event
        .get("metered_limit_name")
        .or_else(|| event.get("limit_name"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.eq_ignore_ascii_case("codex"))
    {
        return;
    }
    let mut limits = json!({});
    for key in ["primary", "secondary"] {
        let w = &event["rate_limits"][key];
        if w.is_object() {
            limits[key] = json!({"usedPercent":w["used_percent"],"windowDurationMins":w["window_minutes"],"resetsAt":w["reset_at"]});
        }
    }
    let credits = &event["credits"];
    if credits["has_credits"].is_boolean() && credits["unlimited"].is_boolean() {
        limits["credits"] = json!({"hasCredits":credits["has_credits"],"unlimited":credits["unlimited"],"balance":credits["balance"]});
    }
    siwc::quota::observe_notification(ops, id, provider, &json!({"rateLimits":limits}));
}

pub(super) fn validate(request: &Request, history: &[Value]) -> Result<()> {
    if request.compact
        || !supported_input(request, history)
        || crate::media::history_has(history, "input_audio")
        || crate::media::history_has(history, "input_video_reference")
        || request.tools.iter().any(|t| {
            !matches!(
                t["type"].as_str(),
                Some("namespace" | "web_search" | "function" | "custom")
            )
        })
        || history.iter().any(|i| {
            !matches!(
                i["type"].as_str(),
                Some(
                    "message"
                        | "reasoning"
                        | "compaction"
                        | "context_compaction"
                        | "configuration_update"
                        | "function_call"
                        | "custom_tool_call"
                        | "function_call_output"
                        | "custom_tool_call_output"
                        | "additional_tools"
                        | "web_search_call"
                )
            )
        })
    {
        return Err(siwc::unsupported());
    }
    Ok(())
}

// Do not use the desktop frame serializer: the public API expects the full
// transcript and no internal turn metadata, compression or previous ID.
fn post(
    access: &Access,
    request: &Request,
    history: &[Value],
    key: Option<String>,
) -> Result<codex_client::Request> {
    validate(request, history)?;
    let mut options = protocol::Options::new(request);
    options.replay_search(history);
    let flat = |tool: &Value| matches!(tool["type"].as_str(), Some("function" | "custom"));
    let mut catalog = None;
    if options.tools.iter().any(flat) {
        let tools = options.tools.iter().filter(|t| flat(t)).collect::<Vec<_>>();
        catalog = Some(json!({"type":"additional_tools","role":"developer","tools":tools}));
        options.tools.to_mut().retain(|t| !flat(t));
    }
    let mut options = serde_json::to_value(options)?;
    if let Some(key) = key {
        options["prompt_cache_key"] = Value::String(key);
    }
    let mut encoded = EncodedJsonBody::encode(&crate::profiles::responses_wire::Body::http(
        &options,
        wire::PlanInput(history, request, catalog),
    ))?;
    encoded.omit_from_logs();
    let api = protocol::provider(access.endpoint().to_owned(), access.headers()?);
    let mut req = api.build_request(Method::POST, codex_api::RESPONSES_PATH);
    req.body = Some(RequestBody::EncodedJson(encoded));
    req.timeout = Some(TIMEOUT);
    req.response_body_limit_bytes = Some(64 * 1024 * 1024);
    req.headers
        .insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
    Ok(req)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn execute(
    profiles: &Profiles,
    job: &RequestJob,
    ops: &Operations,
    request: &Request,
    history: &[Value],
    outgoing: &mpsc::Sender<Value>,
    cancel: &CancellationToken,
    observed: &mut Option<StreamSummary>,
) -> Result<()> {
    let access = profiles.siwc_access(job.account).await?;
    job.check_route(ops, &access.provider(&job.model), &job.model)?;
    let proxy = profiles.account_proxy(job.account).resolved().await?;
    let route = pool::Route::plan(job, &proxy, &access)?;
    let http = profiles.official_pool.http(route, &proxy, cancel)?;
    let request = request.with_history(history)?;
    let key = compaction::transport::session(job, &request)?;
    let req = post(&access, &request, history, key)?;
    let transport = ReqwestTransport::new(http).without_request_logging();
    profiles.require_private_siwc()?;
    job.revalidate(ops)?;
    request.native_observation.check()?;
    if cancel.is_cancelled() {
        return Err(Error::new("REQUEST_CANCELLED", "请求已取消。"));
    }
    ops.record_direct_transport(job.request_id, "sse", "账户使用 B 方案直连上游")?;
    stream_with_quota(
        &transport,
        req,
        &request,
        outgoing,
        observed,
        Some((ops, job.account, &job.provider)),
    )
    .await
    .map_err(siwc::request_error)
}

pub(super) async fn catalog(
    profiles: &Profiles,
    id: Uuid,
    access: &Access,
    model: Option<&str>,
) -> Result<(Provider, NativeCapabilities)> {
    let mut raw = access.model_catalog(&profiles.account_proxy(id)).await?;
    let models = raw["models"]
        .as_array_mut()
        .filter(|v| v.len() <= 512)
        .ok_or_else(invalid)?;
    models.retain(|m| {
        m["visibility"] == "list"
            && m["slug"]
                .as_str()
                .is_some_and(crate::provider::valid_model_id)
    });
    let selected = model
        .or_else(|| models.first()?["slug"].as_str())
        .filter(|name| models.iter().any(|m| m["slug"] == *name))
        .ok_or_else(|| Error::new("SIWC_MODELS", "该模型不在 SIWC 账户可用目录中。"))?
        .to_owned();
    let mut provider = access.provider(&selected);
    let mut caps = account::catalog::parse(&raw, &mut provider, Some(&selected))?;
    caps.image_generation = Some(false);
    for model in &mut caps.models {
        if let Some(inputs) = model["inputModalities"].as_array_mut() {
            inputs.retain(|v| v == "text" || v == "image");
        }
    }
    Ok((provider, caps))
}

async fn run_sample(
    profiles: &Profiles,
    id: Uuid,
    access: &Access,
    request: &Request,
    outgoing: mpsc::Sender<Value>,
) -> Result<StreamSummary> {
    let proxy = profiles.account_proxy(id).resolved().await?;
    let transport = ReqwestTransport::new(client(&proxy)?).without_request_logging();
    let req = post(access, request, &request.input, None)?;
    profiles.require_private_siwc()?;
    let mut observed = None;
    let provider = access.provider(&request.model);
    stream_with_quota(
        &transport,
        req,
        request,
        &outgoing,
        &mut observed,
        profiles
            .proxy_settings
            .as_deref()
            .map(|ops| (ops, id, &provider)),
    )
    .await
    .map_err(siwc::request_error)?;
    observed.ok_or_else(invalid)
}

pub(super) async fn sample(
    profiles: &Profiles,
    id: Uuid,
    model: Option<&str>,
    effort: Option<String>,
    history: Vec<Value>,
    outgoing: mpsc::Sender<Value>,
) -> Result<StreamSummary> {
    let access = profiles.siwc_access(id).await?;
    let (provider, _) = catalog(profiles, id, &access, model).await?;
    let mut body = json!({"model":provider.model,"input":history,"store":false,"stream":true,"tools":[],"tool_choice":"none"});
    if let Some(effort) = effort {
        body["reasoning"] = json!({"effort":effort});
    }
    let request = Request::parse(body)?;
    deliver(
        &outgoing,
        json!({"type":"test.ready","model":provider.model}),
    )
    .await?;
    run_sample(profiles, id, &access, &request, outgoing).await
}

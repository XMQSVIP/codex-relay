//! Common wire format. Preserve arbitrary Responses tool choices and raw output events
//! that the high-level agent stream would otherwise project onto ResponseEvent.
use super::*;
use codex_api::{Provider as ApiProvider, RESPONSES_PATH, RetryConfig};
use reqwest::header::HeaderMap;

pub(super) fn endpoint(
    credential: &oauth::Credential,
    ua: HeaderValue,
    turn: &identity::Turn,
) -> Result<ApiProvider> {
    let mut headers = codex_api::build_session_headers(Some(turn.session()), Some(turn.thread()));
    for (name, value) in [
        ("x-client-request-id", turn.thread()),
        ("x-codex-window-id", turn.window()),
        ("x-codex-turn-metadata", turn.turn_json()),
    ] {
        let mut value = HeaderValue::from_str(&value)
            .map_err(|_| Error::new("PROVIDER_CONFIG", "无法创建 B 方案会话头。"))?;
        value.set_sensitive(true);
        headers.insert(name, value);
    }
    authorized(credential, ua, turn, headers)
}

pub(super) fn authorized(
    credential: &oauth::Credential,
    ua: HeaderValue,
    turn: &identity::Turn,
    mut headers: HeaderMap,
) -> Result<ApiProvider> {
    if let Some(name) = ua.to_str().ok().and_then(user_agent::originator) {
        headers.insert(
            "originator",
            HeaderValue::from_str(name)
                .map_err(|_| Error::new("PROVIDER_CONFIG", "上游 UA 中的客户端名称无效。"))?,
        );
    }
    headers.insert(USER_AGENT, ua);
    let invalid = || Error::new("OAUTH_CREDENTIAL_INVALID", "无法构造账户认证信息。");
    let mut bearer = HeaderValue::from_str(&format!("Bearer {}", credential.access_token))
        .map_err(|_| invalid())?;
    bearer.set_sensitive(true);
    headers.insert(AUTHORIZATION, bearer);
    let mut account =
        HeaderValue::from_str(&credential.identity.account_id).map_err(|_| invalid())?;
    account.set_sensitive(true);
    headers.insert(codex_client::CHATGPT_ACCOUNT_ID_HEADER, account);
    #[cfg(not(test))]
    let base_url = format!("{ORIGIN}/codex");
    #[cfg(test)]
    let base_url = tests::base_url();
    // Match the upstream trusted-origin rule, with an even narrower fixed endpoint.
    if base_url == format!("{ORIGIN}/codex") {
        let mut installation =
            HeaderValue::from_str(&turn.installation()).map_err(|_| invalid())?;
        installation.set_sensitive(true);
        headers.insert("x-codex-installation-id", installation);
    }
    Ok(provider(base_url, headers))
}

// HTTP and WS share the same provider snapshot. A reused WS has already
// matched the complete UA in the route key, including the client version.
fn metadata(api: &ApiProvider, turn: &identity::Turn) -> Value {
    let mut data = turn.metadata();
    if let Some(name) = api.headers.get("originator").and_then(|v| v.to_str().ok()) {
        data["originator"] = Value::String(name.to_owned());
    }
    data
}

pub(super) fn provider(base_url: String, headers: HeaderMap) -> ApiProvider {
    ApiProvider {
        name: "openai".into(),
        base_url,
        query_params: None,
        headers,
        retry: RetryConfig {
            max_attempts: 1,
            base_delay: Duration::ZERO,
            retry_429: false,
            retry_5xx: false,
            retry_transport: false,
        },
        // Required by Provider. Our raw HTTP and WS readers apply the phase
        // deadlines themselves, including during upload and response headers.
        stream_idle_timeout: crate::upstream::Progress::OUTPUT_IDLE,
    }
}

#[derive(serde::Serialize)]
struct Reasoning<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context: Option<codex_api::ReasoningContext>,
}

#[derive(serde::Serialize)]
struct Text<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    format: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    verbosity: Option<&'a str>,
}

#[derive(serde::Serialize)]
pub(super) struct Options<'a> {
    #[serde(skip)]
    request: &'a Request,
    model: &'a str,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    service_tier: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<&'a str>,
    pub(super) tools: std::borrow::Cow<'a, [Value]>,
    tool_choice: Value,
    parallel_tool_calls: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<Reasoning<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<Text<'a>>,
    store: bool,
    include: [&'static str; 1],
}
impl<'a> Options<'a> {
    pub(super) fn new(request: &'a Request) -> Self {
        // Match codex_api::Reasoning on both HTTP and WS after catalog validation.
        let effort = request.reasoning["effort"].as_str().map(|id| {
            id.parse::<u64>()
                .map(Value::from)
                .unwrap_or_else(|_| Value::from(id))
        });
        let summary = request.reasoning["summary"]
            .as_str()
            .filter(|s| *s != "none");
        let context = request
            .reasoning_context_all_turns
            .then_some(codex_api::ReasoningContext::AllTurns);
        // Request::parse supplies a plain text format even when the caller sent
        // no text controls. Retain explicit JSON formats and verbosity only.
        let format = request.text.get("format").filter(|f| f["type"] != "text");
        let verbosity = request.text["verbosity"].as_str();
        Self {
            request,
            model: &request.model,
            stream: true,
            service_tier: request.service_tier.as_deref(),
            instructions: request.instructions.as_deref().filter(|v| !v.is_empty()),
            tools: video::tools(request),
            tool_choice: wire::choice(&request.tool_choice),
            parallel_tool_calls: request.parallel_tool_calls.unwrap_or(true),
            reasoning: (effort.is_some() || summary.is_some() || context.is_some()).then_some(
                Reasoning {
                    effort,
                    summary,
                    context,
                },
            ),
            text: (format.is_some() || verbosity.is_some()).then_some(Text { format, verbosity }),
            store: false,
            include: ["reasoning.encrypted_content"],
        }
    }
    pub(super) fn replay_search(&mut self, history: &[Value]) {
        if !history.iter().any(|v| v["type"] == "web_search_call")
            || self.tools.iter().any(|t| t["type"] == "web_search")
        {
            return;
        }
        if self.tools.is_empty() {
            self.tool_choice = serde_json::json!("none");
        }
        self.tools
            .to_mut()
            .push(serde_json::json!({"type":"web_search","external_web_access":false}));
    }
    fn request_options(&self, api: &ApiProvider, turn: &identity::Turn) -> Result<Value> {
        // Session matching uses Options alone. Add correlation data only to
        // the outgoing copy, after resolving the account and connection.
        let mut options = serde_json::to_value(self)?;
        options["client_metadata"] = metadata(api, turn);
        options["prompt_cache_key"] = Value::String(turn.session());
        Ok(options)
    }
    pub(super) fn post(
        &self,
        api: &ApiProvider,
        input: &[Value],
        turn: &identity::Turn,
    ) -> Result<codex_client::Request> {
        let options = self.request_options(api, turn)?;
        let mut encoded = EncodedJsonBody::encode(&crate::profiles::responses_wire::Body::http(
            &options,
            wire::Input(input, Some(self.request)),
        ))?;
        encoded.omit_from_logs();
        let mut req = api.build_request(Method::POST, RESPONSES_PATH);
        req.body = Some(RequestBody::EncodedJson(encoded));
        // This path only serves the Codex backend with ChatGPT OAuth. Let the
        // pinned transport encode the body and set Content-Encoding together.
        req.compression = codex_client::RequestCompression::Zstd;
        req.response_body_limit_bytes = Some(64 * 1024 * 1024);
        req.headers
            .insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
        Ok(req)
    }
    pub(super) fn frame(
        &self,
        api: &ApiProvider,
        input: &[Value],
        previous_response_id: Option<&str>,
        turn: &identity::Turn,
    ) -> Result<String> {
        let options = self.request_options(api, turn)?;
        Ok(serde_json::to_string(
            &crate::profiles::responses_wire::Body::websocket(
                &options,
                wire::Input(input, Some(self.request)),
                previous_response_id,
            ),
        )?)
    }
}

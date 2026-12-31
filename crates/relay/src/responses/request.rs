mod compaction;

use super::{invalid, tool_catalog::Layout};
use crate::error::Result;
use serde_json::{Value, json};
use std::collections::HashMap;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub(super) struct Connection {
    pub stop: CancellationToken,
    pub client: CancellationToken,
}

// Only relay-owned identities may select upstream cache affinity. App-server
// summary events expose the root thread and turn but not its internal window.
#[derive(Clone)]
pub(crate) struct PredictionParent {
    pub thread: uuid::Uuid,
    pub turn: uuid::Uuid,
    pub session: uuid::Uuid,
    pub origin: PredictionOrigin,
}

#[derive(Clone)]
pub(crate) enum PredictionOrigin {
    Native(crate::backend::NativeIdentity),
    Official(codex_protocol::ContextWindowId),
}

#[derive(Clone)]
pub struct Request {
    // Assigned by the relay after parsing. Never part of the model input or reuse identity.
    pub(super) request_id: Option<uuid::Uuid>,
    pub(crate) body_bytes: usize,
    pub(crate) official_identity: Option<super::affinity::identity::Identity>,
    // Actual upstream identifiers for the source turn, shared with the delivery pump.
    pub(crate) official_turn: std::sync::Arc<std::sync::OnceLock<PredictionParent>>,
    pub(crate) official_connection: std::sync::Weak<super::Store>,
    pub(super) original: std::sync::Arc<Value>,
    pub(super) routing_cache_key: Option<[u8; 32]>,
    pub(crate) client_session: Option<[u8; 32]>,
    pub(crate) scoped_fork: bool,
    pub(super) compaction_branch: Option<super::affinity::CompactionBranch>,
    pub(super) identity: super::affinity::identity::Body,
    pub(crate) reuse_allowed: bool,
    pub(crate) identity_issue: Option<super::affinity::identity::IdentityIssue>,
    pub(crate) native_observation: std::sync::Arc<crate::profiles::continuations::Observation>,
    pub model: String,
    pub input: Vec<Value>,
    // The resolved ledger may end with input inherited from previous_response_id.
    pub(super) has_new_input: bool,
    pub stream: bool,
    pub store: bool,
    pub previous: Option<String>,
    pub instructions: Option<String>,
    pub tools: Vec<Value>,
    pub(super) video_ids: std::collections::HashSet<String>,
    layout: Layout,
    top_level_tools: std::sync::Arc<Vec<Value>>,
    full_catalog: Option<std::sync::Arc<Vec<Value>>>,
    pub tool_choice: Value,
    pub parallel_tool_calls: Option<bool>,
    pub reasoning: Value,
    pub(crate) reasoning_context_all_turns: bool,
    // Retain the original controls separately from the resolved routing view.
    pub(crate) initial_effort: Option<String>,
    pub(crate) explicit_reasoning_context: bool,
    pub(crate) include_encrypted_output: bool,
    pub(crate) unsupported_generation_limit: Option<&'static str>,
    pub(super) effort_defaulted: bool,
    pub text: Value,
    pub metadata: Value,
    pub service_tier: Option<String>,
    pub parameter_handling: Vec<Value>,
    pub cyber_access_program: Option<String>,
    pub client_metadata: Option<Value>,
    pub subagent_kind: Option<String>,
    pub compact: bool,
    pub(crate) compact_endpoint: bool,
    pub(super) replayable: bool,
    pub(super) replayed_reasoning: bool,
    pub(crate) omitted: super::replay::Omitted,
    // Transient wire options for explicit compaction; never sent to app-server or storage.
    pub(crate) compaction_body: Option<Value>,
    pub(super) control: Option<std::sync::Arc<super::control::Control>>,
    pub(super) connection: Option<Connection>,
}
pub(super) fn compaction_options(v: &Value) -> Value {
    Value::Object(
        v.as_object()
            .into_iter()
            .flatten()
            .filter(|(key, _)| key.as_str() != "input")
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    )
}

pub(super) fn keys(v: &Value, allowed: &[&str]) -> Result<()> {
    let map = v
        .as_object()
        .ok_or_else(|| invalid("参数必须是 JSON 对象。"))?;
    if let Some(key) = map.keys().find(|k| !allowed.contains(&k.as_str())) {
        return Err(invalid(&format!("当前原生接口不支持参数：{key}")));
    }
    Ok(())
}
fn boolean(v: &Value, key: &str, default: bool) -> Result<bool> {
    if v[key].is_null() {
        Ok(default)
    } else {
        v[key]
            .as_bool()
            .ok_or_else(|| invalid(&format!("{key} 必须是布尔值。")))
    }
}
fn optional_string(v: &Value, key: &str) -> Result<Option<String>> {
    if v[key].is_null() {
        Ok(None)
    } else {
        v[key]
            .as_str()
            .map(|s| Some(s.into()))
            .ok_or_else(|| invalid(&format!("{key} 必须是字符串。")))
    }
}
fn nonempty<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 256)
        .ok_or_else(|| invalid(&format!("{key} 缺失或无效。")))
}
fn audio_part(part: &Value) -> Result<()> {
    keys(part, &["type", "audio_url"])?;
    crate::media::inline_audio(
        part["audio_url"]
            .as_str()
            .ok_or_else(|| invalid("input_audio.audio_url 必须是内嵌音频。"))?,
    )?;
    Ok(())
}
pub(crate) fn tool_output(value: &Value) -> Result<()> {
    if value.is_string() {
        return Ok(());
    }
    let parts = value
        .as_array()
        .ok_or_else(|| invalid("function_call_output.output 必须是字符串或内容数组。"))?;
    for part in parts {
        match part["type"].as_str() {
            Some("input_text") => {
                keys(part, &["type", "text"])?;
                if !part["text"].is_string() {
                    return Err(invalid("工具结果 input_text.text 必须是字符串。"));
                }
            }
            Some("encrypted_content") => {
                keys(part, &["type", "encrypted_content"])?;
                if !part["encrypted_content"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty())
                {
                    return Err(invalid("工具结果 encrypted_content 必须为非空字符串。"));
                }
            }
            Some("input_audio") => audio_part(part)?,
            Some("input_image") => {
                keys(part, &["type", "image_url", "detail"])?;
                crate::media::response_image(
                    part["image_url"]
                        .as_str()
                        .ok_or_else(|| invalid("工具结果图片内容无效。"))?,
                )?;
                if !part["detail"].is_null()
                    && !["auto", "low", "high", "original"]
                        .contains(&part["detail"].as_str().unwrap_or(""))
                {
                    return Err(invalid("工具结果图片 detail 无效。"));
                }
            }
            _ => {
                return Err(invalid(
                    "工具结果支持 input_text、内嵌 input_image、input_audio 和 encrypted_content。视频请提供画面和音轨。",
                ));
            }
        }
    }
    Ok(())
}

/// Validate the optional reasoning content carried by the native Responses
/// history. The official Codex protocol supports both the provider-neutral
/// `text` variant and the OpenAI `reasoning_text` variant.
pub(super) fn validate_reasoning_content(value: &Value) -> Result<()> {
    if value.is_null() {
        return Ok(());
    }
    let parts = value
        .as_array()
        .ok_or_else(|| invalid("reasoning.content 必须是内容数组或 null。"))?;
    for part in parts {
        keys(part, &["type", "text"])?;
        if !["reasoning_text", "text"].contains(&part["type"].as_str().unwrap_or(""))
            || !part["text"].is_string()
        {
            return Err(invalid(
                "reasoning.content 目前只支持 reasoning_text 和 text。",
            ));
        }
    }
    Ok(())
}

impl Request {
    pub(crate) fn needs_model_effort(&self) -> bool {
        self.effort_defaulted
    }

    pub(crate) fn initial_tools(&self) -> &[Value] {
        &self.top_level_tools
    }

    pub(crate) fn request_id(&self) -> Option<uuid::Uuid> {
        self.request_id
    }
    pub(crate) fn can_steer(&self) -> bool {
        self.control.is_some()
    }
    pub(crate) fn stop_requested(&self) -> bool {
        self.control
            .as_ref()
            .is_some_and(|c| c.interrupt_requested())
    }
    pub(crate) fn steering_channel(
        &self,
    ) -> Option<tokio::sync::mpsc::Receiver<super::SteerCommand>> {
        self.control.as_ref().map(|c| c.steering_channel())
    }
    pub(crate) fn commit_step(
        &self,
        output: &[Value],
        items: Vec<Value>,
        limits: Vec<super::RequestLimit>,
    ) {
        if let Some(control) = &self.control {
            control.commit_step(output, items, limits);
        }
    }
    pub(crate) fn upstream_interrupts(
        &self,
    ) -> Option<tokio::sync::mpsc::Receiver<tokio::sync::oneshot::Sender<Result<()>>>> {
        let control = self.control.as_ref()?;
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        control.interrupt_channel(tx);
        Some(rx)
    }
    pub(crate) fn client_disconnected(&self) -> bool {
        self.connection.as_ref().is_some_and(|connection| {
            connection.client.is_cancelled() && !connection.stop.is_cancelled()
        })
    }

    pub(crate) fn session_cache_hint(&self) -> bool {
        self.client_session.is_some() && self.client_session == self.routing_cache_key
    }
    pub(crate) fn native_compaction_candidate(&self) -> bool {
        self.compact
            && self.reuse_allowed
            && !self.scoped_fork
            && self.omitted.is_empty()
            && (self.session_cache_hint()
                || self.compaction_branch.is_some_and(|(root, _)| {
                    self.client_session.is_some() && self.routing_cache_key == Some(root)
                }))
    }

    pub fn parse(v: Value) -> Result<Self> {
        Self::parse_with_headers(v, Default::default())
    }
    pub(crate) fn parse_with_headers(
        v: Value,
        headers: super::affinity::identity::Headers,
    ) -> Result<Self> {
        if !v["prompt_cache_options"].is_null() {
            return Err(invalid(
                "当前原生 app-server 线路不支持 prompt_cache_options。请使用支持该字段的 Responses API Key 直连线路。",
            ));
        }
        // Desktop can keep the initial effort at the top level and append
        // configuration_update items when the user changes it mid-conversation.
        let reasoning_context_all_turns = v["reasoning"]["context"] == "all_turns";
        let explicit_reasoning_context = !v["reasoning"]["context"].is_null();
        let include_encrypted_output = v["include"].as_array().is_some_and(|fields| {
            fields
                .iter()
                .any(|field| field == "output.encrypted_content")
        });
        let unsupported_generation_limit = if !v["max_output_tokens"].is_null() {
            Some("max_output_tokens")
        } else if !v["context_management"].is_null()
            && !v["context_management"]
                .as_array()
                .is_some_and(Vec::is_empty)
        {
            Some("context_management")
        } else {
            None
        };
        let replayable = super::replay::local_options(&v);
        let metadata_compact = super::metadata_compaction(&v, headers);
        let compaction_body = (metadata_compact
            || v["input"].as_array().is_some_and(|items| {
                items
                    .iter()
                    .any(|item| item["type"] == "compaction_trigger")
            }))
        .then(|| compaction_options(&v));
        let identity = super::affinity::identity::Body::parse(&v);
        let routing_cache_key = v["prompt_cache_key"]
            .as_str()
            .filter(|key| !key.chars().any(char::is_control))
            .map(str::trim)
            .filter(|key| !key.is_empty() && key.len() <= 512)
            .and_then(|key| crate::profiles::warm::digest(&key).ok());
        let original =
            std::sync::Arc::new(crate::operations::request_content::request_snapshot(&v));
        let parameter_handling = super::compatibility::diagnose(&v);
        let cyber_access_program = match v["access_programs"]["cyber"].as_str() {
            Some("standard") => Some("standard".into()),
            Some("daybreak_blue") => Some("daybreakBlue".into()),
            Some("daybreak_red") => Some("daybreakRed".into()),
            _ => None,
        };
        let client_metadata = super::compatibility::client_metadata(&v);
        let subagent_kind = crate::subagent::from_body(&v);
        let mut v = super::compatibility::normalize(v)?;
        // Accept the public option, but never persist response bodies.
        boolean(&v, "store", false)?;
        let model = nonempty(&v, "model")?.to_owned();
        // Codex 0.179 drops "fast" in serviceTierForTurn. Both native
        // tier fields reliably forward "priority" to the model provider.
        let service_tier = match optional_string(&v, "service_tier")?.as_deref() {
            Some("fast") => Some("priority".to_owned()),
            tier => tier.map(str::to_owned),
        };
        if service_tier
            .as_deref()
            .is_some_and(|s| !["auto", "default", "flex", "priority", "ultrafast"].contains(&s))
        {
            return Err(invalid(
                "service_tier 仅支持 auto/default/flex/fast/priority/ultrafast。",
            ));
        }
        let tool_choice = if v["tool_choice"].is_null() {
            json!("auto")
        } else {
            v["tool_choice"].clone()
        };
        let body_bytes = crate::media::json_size(&v)?;
        let top_level_tools = super::tool_catalog::parse_owned(v["tools"].take())?;
        // Normalization drops status on reasoning and tool outputs. Check the
        // replayed turn before those fields disappear from the native input.
        let replayed_reasoning = replayable
            && v["previous_response_id"].is_null()
            && v["input"].as_array().is_some_and(|items| {
                items.last().is_some_and(|last| last["type"] == "reasoning")
                    && items
                        .iter()
                        .rev()
                        .take_while(|item| item["role"] != "user")
                        .all(|item| item["status"].is_null() || item["status"] == "completed")
            });
        let input = normalize_input(v["input"].take())?;
        let compact = input
            .iter()
            .any(|item| item["type"] == "compaction_trigger");
        if compact
            && (input
                .last()
                .is_none_or(|v| v["type"] != "compaction_trigger")
                || input
                    .iter()
                    .filter(|v| v["type"] == "compaction_trigger")
                    .count()
                    != 1)
        {
            return Err(invalid("compaction_trigger 必须是最后且唯一的压缩控制项。"));
        }
        let tools = super::tool_catalog::resolve(&top_level_tools, &input)?;
        let video_ids =
            super::video::sources(&input, &tools, v["previous_response_id"].is_string())?;
        let mut reasoning = if v["reasoning"].is_null() {
            json!({})
        } else {
            v["reasoning"].clone()
        };
        keys(&reasoning, &["effort", "summary"])?;
        if !reasoning["effort"].is_null() {
            normalize_effort(&mut reasoning)?;
        }
        if let Some(s) = optional_string(&reasoning, "summary")? {
            if !["auto", "concise", "detailed", "none"].contains(&s.as_str()) {
                return Err(invalid("reasoning.summary 无效。"));
            }
        }
        let mut text = if v["text"].is_null() {
            json!({"format":{"type":"text"}})
        } else {
            v["text"].clone()
        };
        keys(&text, &["format", "verbosity"])?;
        if let Some(verbosity) = optional_string(&text, "verbosity")? {
            if !["low", "medium", "high"].contains(&verbosity.as_str()) {
                return Err(invalid("text.verbosity 仅支持 low/medium/high。"));
            }
        }
        if text["format"].is_null() {
            text["format"] = json!({"type":"text"});
        }
        if !text["format"].is_null() {
            let f = &text["format"];
            match f["type"].as_str() {
                Some("text" | "json_object") => keys(f, &["type"])?,
                Some("json_schema") => {
                    keys(f, &["type", "name", "schema", "description", "strict"])?;
                    nonempty(f, "name")?;
                    boolean(f, "strict", true)?;
                    if !f["schema"].is_object() {
                        return Err(invalid("text.format.schema 必须是对象。"));
                    }
                }
                _ => {
                    return Err(invalid(
                        "text.format 必须是对象，type 仅支持 text、json_object 或 json_schema。",
                    ));
                }
            }
        }
        let metadata = if v["metadata"].is_null() {
            json!({})
        } else {
            v["metadata"].clone()
        };
        if !metadata.as_object().is_some_and(|m| {
            m.len() <= 16
                && m.iter().all(|(k, v)| {
                    k.chars().count() <= 64 && v.as_str().is_some_and(|s| s.chars().count() <= 512)
                })
        }) {
            return Err(invalid(
                "metadata 最多 16 个字符串键值对，键/值长度上限为 64/512。",
            ));
        }
        Ok(Self {
            request_id: None,
            body_bytes,
            original,
            routing_cache_key,
            official_identity: None,
            official_turn: Default::default(),
            official_connection: Default::default(),
            client_session: None,
            scoped_fork: false,
            identity,
            compaction_branch: None,
            reuse_allowed: true,
            identity_issue: None,
            native_observation: Default::default(),
            model,
            video_ids,
            layout: Layout::select(&tools, &top_level_tools, &input, &tool_choice),
            has_new_input: !input.is_empty(),
            input,
            stream: boolean(&v, "stream", false)?,
            store: false,
            previous: optional_string(&v, "previous_response_id")?,
            instructions: optional_string(&v, "instructions")?,
            tools,
            top_level_tools: std::sync::Arc::new(top_level_tools),
            full_catalog: None,
            tool_choice,
            parallel_tool_calls: v["parallel_tool_calls"].as_bool(),
            initial_effort: reasoning["effort"].as_str().map(str::to_owned),
            explicit_reasoning_context,
            include_encrypted_output,
            unsupported_generation_limit,
            reasoning,
            reasoning_context_all_turns,
            effort_defaulted: false,
            text,
            metadata,
            service_tier,
            parameter_handling,
            cyber_access_program,
            client_metadata,
            subagent_kind,
            compact: compact || metadata_compact,
            replayable,
            replayed_reasoning,
            omitted: Default::default(),
            compact_endpoint: false,
            compaction_body,
            control: None,
            connection: None,
        })
    }
    pub fn has_tool(&self, name: &str) -> bool {
        self.has_scoped_tool(None, name)
    }
    pub fn has_scoped_tool(&self, namespace: Option<&str>, name: &str) -> bool {
        self.tool_choice != "none"
            && (crate::protocol_tools::allows(&self.tools, namespace, name)
                || self.is_custom_tool(namespace, name))
    }
    pub fn is_custom_tool(&self, namespace: Option<&str>, name: &str) -> bool {
        super::tool_catalog::is_custom(&self.tools, namespace, name)
    }
    pub(super) fn client_tool_identity(
        &self,
        namespace: Option<&str>,
        name: &str,
    ) -> Option<(Option<String>, String)> {
        if self.tool_choice == "none" {
            return None;
        }
        if let Layout::Desktop(layout) = &self.layout {
            return layout.client_identity(namespace, name);
        }
        super::tool_catalog::client_identity(&self.tools, namespace, name)
    }
    pub(super) fn isolated_tools(&self) -> bool {
        !matches!(self.layout, Layout::Standard)
    }
    pub(super) fn repeated_catalog(&self, item: &Value) -> bool {
        self.layout.represents(item, self.declared_tools())
    }
    pub(super) fn output_tool_identity(
        &self,
        namespace: Option<&str>,
        name: &str,
    ) -> Option<(Option<String>, String)> {
        if let Layout::Desktop(layout) = &self.layout
            && let Some(identity) = layout.client_identity(namespace, name)
        {
            return Some(identity);
        }
        super::tool_catalog::output_identity(&self.tools, namespace, name)
    }
    pub fn with_history(&self, history: &[Value]) -> Result<Self> {
        let mut request = self.clone();
        request.resolve_history(history)?;
        Ok(request)
    }
    // Resolve previous_response_id before applying the same effective effort to
    // generation and both native compaction entry points. Internal probes opt out.
    pub(super) fn resolve_client_history(&mut self, history: &mut [Value]) -> Result<()> {
        super::normalize_effort_updates(history);
        self.resolve_history(history)?;
        self.effort_defaulted = self.reasoning["effort"].is_null();
        if self.effort_defaulted || self.reasoning["effort"] == "none" {
            self.reasoning["effort"] = json!(super::DEFAULT_EFFORT);
        }
        // An all_turns request can carry the window's initial standard effort
        // at the top level and the effective effort in configuration_update.
        // Never retain a superseded numeric/custom value across validation.
        if let Some(body) = &mut self.compaction_body
            && !(self.reasoning_context_all_turns
                && body["reasoning"]["effort"]
                    .as_str()
                    .is_some_and(|e| e != "none" && standard_effort(e))
                && self.reasoning["effort"]
                    .as_str()
                    .is_some_and(standard_effort))
        {
            body["reasoning"]["effort"] = self.reasoning["effort"].clone();
        }
        Ok(())
    }
    pub(super) fn resolve_history(&mut self, history: &[Value]) -> Result<()> {
        self.tools = super::tool_catalog::resolve(&self.top_level_tools, history)?;
        self.video_ids = super::video::sources(history, &self.tools, false)?;
        self.full_catalog = self
            .tool_choice
            .is_object()
            .then(|| std::sync::Arc::new(self.tools.clone()));
        super::tool_policy::select(&mut self.tools, &self.tool_choice)?;
        self.layout = Layout::select(
            &self.tools,
            &self.top_level_tools,
            history,
            &self.tool_choice,
        );
        let effort = effective_effort(&self.reasoning, history, self.reasoning_context_all_turns);
        if !effort.is_null() {
            self.reasoning["effort"] = effort.clone();
        }
        Ok(())
    }
    pub(super) fn declared_tools(&self) -> &[Value] {
        self.full_catalog.as_deref().unwrap_or(&self.tools)
    }
    pub(super) fn native_input<'a>(
        &self,
        history: &'a [Value],
        offset: Option<usize>,
    ) -> Vec<std::borrow::Cow<'a, Value>> {
        let mut items = self.project_tools(history, offset);
        if !self.omitted.is_empty() {
            items.retain(|item| self.omitted.keep(item));
        }
        items
    }
    fn project_tools<'a>(
        &self,
        history: &'a [Value],
        offset: Option<usize>,
    ) -> Vec<std::borrow::Cow<'a, Value>> {
        if let Layout::Desktop(layout) = &self.layout {
            return layout.native_input(history, offset);
        }
        // Named choices register just the selected tool. Do not reintroduce
        // other tools via historical additional_tools or tool_search_output.
        let mut items = super::tool_catalog::native_input(
            history,
            self.tool_choice == "none" || self.tool_choice.is_object(),
            &self.tools,
            offset,
        );
        if matches!(self.layout, Layout::Standalone) {
            items.retain(|item| item["type"] != "additional_tools");
        }
        items
    }
    pub fn dynamic_tools(&self) -> Vec<Value> {
        if self.tool_choice == "none" {
            vec![]
        } else if let Layout::Desktop(layout) = &self.layout {
            layout.native(&self.tools)
        } else {
            super::tool_catalog::native(&self.tools)
        }
    }
    pub fn required_features(&self, history: &[Value]) -> Result<Vec<crate::operations::Feature>> {
        use crate::operations::Feature;
        let mut features = vec![];
        if crate::media::history_has(history, "input_image") {
            features.push(Feature::ImageInput);
        }
        if crate::media::history_has(history, "input_audio") {
            features.push(Feature::AudioInput);
        }
        if self.tools.iter().any(|t| t["type"] == "namespace") {
            features.push(Feature::NamespacedTools);
        }
        for (name, feature) in [
            ("web_search", Feature::WebSearch),
            ("image_generation", Feature::ImageGeneration),
        ] {
            if self.tool_choice != "none" && self.tools.iter().any(|t| t["type"] == name) {
                features.push(feature);
            }
        }
        Ok(features)
    }
    pub fn apply_thread(&self, params: &mut Value) {
        self.apply_thread_for_model(params, false);
    }
    pub(super) fn apply_thread_for_model(&self, params: &mut Value, use_responses_lite: bool) {
        if self.isolated_tools() {
            params["isolatedDynamicTools"] = json!(true);
        }
        if self.tool_choice != "none"
            && let Some(tool) = self.tools.iter().find(|tool| tool["type"] == "web_search")
        {
            super::search::apply(tool, params);
        }
        if crate::native_cache::enabled() {
            // Official live-turn settings updates require this feature. Only
            // effort, summary and tier are updated after validating a tool wait.
            params["config"]["features.step_model_switching"] = json!(true);
            // The outer client owns the transcript. Codex may append its own
            // <turn_aborted> on the next request; never add a hidden second one.
            params["config"]["agents.interrupt_message"] = json!(false);
        }
        // The isolated native tool policy can render base instructions twice.
        // Clear the built-in base prompt and put caller text in the initial developer context.
        params["baseInstructions"] = json!("");
        if !self.text["verbosity"].is_null() {
            params["config"]["model_verbosity"] = self.text["verbosity"].clone();
        }
        params["developerInstructions"] = json!(self.developer_instructions(use_responses_lite));
    }
    fn developer_instructions(&self, use_responses_lite: bool) -> String {
        let mut instructions = self.instructions.clone().unwrap_or_default();
        if self.json_object() {
            // app-server exposes outputSchema (strict JSON Schema), but no JSON
            // mode. Do not send an unconstrained schema as strict=true: providers
            // reject it. Use instructions plus validation before emitting text.
            instructions.push_str(
                "\n\nOutput format: Respond with exactly one valid JSON object. \
                 Do not wrap the JSON in Markdown or add prose outside it. \
                 Tool calls may be used when needed; the final answer must be a JSON object.",
            );
        }
        super::tool_policy::instructions(self, &mut instructions, use_responses_lite);
        instructions
    }
    pub fn json_object(&self) -> bool {
        self.text["format"]["type"] == "json_object"
    }
    pub(crate) fn codex_turn(&self) -> bool {
        self.client_metadata
            .as_ref()
            .is_some_and(|m| m["request_kind"] == "turn")
    }
    pub fn apply_turn(&self, params: &mut Value) {
        if let Some(program) = &self.cyber_access_program {
            params["cyberAccessProgram"] = json!(program);
        }
        // Never forward the caller's arbitrary metadata map. Native supplies
        // its own account, device and turn identities.
        if self.codex_turn() {
            params["responsesapiClientMetadata"] = json!({"request_kind":"turn"});
        }
        if let Some(tier) = &self.service_tier {
            // Native "auto" inherits the configured tier; other values override it.
            if tier != "auto" {
                // Responses requests are independent: a priority request must
                // not change the default for subsequent requests on this thread.
                params[if crate::native_cache::enabled() {
                    "serviceTierForTurn"
                } else {
                    "serviceTier"
                }] = json!(tier);
            }
        }
        for (from, to) in [("effort", "effort"), ("summary", "summary")] {
            if !self.reasoning[from].is_null() {
                params[to] = self.reasoning[from].clone();
            }
        }
        if self.text["format"]["type"] == "json_schema" {
            params["outputSchema"] = self.guardian_contract().map_or_else(
                || self.text["format"]["schema"].clone(),
                |contract| contract.native_schema.clone(),
            );
        }
    }
}

/// The official client can expand persistent into developer context and a
/// disabled wire effort. Preserve that form to avoid injecting the mode twice.
pub(crate) fn valid_effort(value: &str) -> bool {
    // Identifiers are also recorded in request metadata. Accept only bounded,
    // printable tokens here. The live native catalog authorizes extensions.
    value.len() <= 64
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}

/// Native RPC uses string identifiers. Keep the same canonical identifier for
/// catalog authorization, history matching and request accounting.
pub(crate) fn effort_id(value: &Value) -> Option<std::borrow::Cow<'_, str>> {
    use std::borrow::Cow;
    if let Some(n) = value.as_u64() {
        return Some(Cow::Owned(n.to_string()));
    }
    let s = value.as_str().filter(|s| valid_effort(s))?;
    if s.bytes().all(|b| b.is_ascii_digit()) {
        return Some(Cow::Owned(s.parse::<u64>().ok()?.to_string()));
    }
    Some(Cow::Borrowed(s))
}

fn normalize_effort(reasoning: &mut Value) -> Result<()> {
    let effort = effort_id(&reasoning["effort"])
        .ok_or_else(|| invalid("reasoning.effort 须为有效的强度名称或无符号 64 位整数。"))?;
    if let std::borrow::Cow::Owned(value) = effort {
        reasoning["effort"] = Value::String(value);
    }
    Ok(())
}

pub(crate) fn standard_effort(value: &str) -> bool {
    matches!(
        value,
        "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "ultra" | "disabled"
    )
}

pub(super) fn effective_effort<'a>(
    reasoning: &'a Value,
    history: &'a [Value],
    all_turns: bool,
) -> &'a Value {
    if (all_turns || reasoning["effort"].is_null())
        && let Some(update) = history
            .iter()
            .rev()
            .find(|item| item["type"] == "configuration_update")
    {
        &update["reasoning"]["effort"]
    } else {
        &reasoning["effort"]
    }
}

pub(super) fn configuration_effort(value: &Value) -> Result<&str> {
    keys(value, &["type", "reasoning"])?;
    keys(&value["reasoning"], &["effort"])?;
    let effort = value["reasoning"]["effort"].as_str().unwrap_or("");
    if !valid_effort(effort) {
        return Err(invalid("configuration_update.reasoning.effort 无效。"));
    }
    Ok(effort)
}

pub(super) fn normalize_input(input: Value) -> Result<Vec<Value>> {
    let values = match input {
        Value::String(text) => {
            let mut item = json!({"role":"user"});
            item["content"] = Value::String(text);
            vec![item]
        }
        Value::Array(values) => values,
        _ => return Err(invalid("input 必须是字符串或消息数组。")),
    };
    values.into_iter().map(|mut v|{
        // Optional native provenance is carried through as opaque JSON. It never
        // selects a local account, workspace, execution policy or credential.
        let mut provenance=serde_json::Map::new();
        if let Some(map)=v.as_object_mut() {
            for key in ["encrypted_content","encrypted_function_args","internal_chat_message_metadata_passthrough","agent"] {
                if key!="encrypted_content" || !matches!(map.get("type").and_then(Value::as_str),Some("reasoning"|"compaction"|"compaction_summary"|"context_compaction")) {
                    if let Some(value)=map.remove(key) { provenance.insert(key.into(),value); }
                }
            }
        }
        let kind=v["type"].as_str().unwrap_or("message").to_owned();
        match kind.as_str() {
            "message" => crate::media::codex_audio_parts(v.get_mut("content"))?,
            "function_call_output" | "custom_tool_call_output" => crate::media::codex_audio_parts(v.get_mut("output"))?,
            _ => (),
        }
        match kind.as_str(){
            "compaction"|"compaction_summary"=>{
                keys(&v,&["type","id","encrypted_content"])?;
                if !v["encrypted_content"].as_str().is_some_and(|v|!v.is_empty()){return Err(invalid("compaction 缺少加密内容。"));}
                v["type"]=json!("compaction");
            },
            "context_compaction"=>{keys(&v,&["type","id","encrypted_content"])?;optional_string(&v,"encrypted_content")?;},
            "compaction_trigger"=>{keys(&v,&["type"])?;},
            "configuration_update"=>{
                normalize_effort(&mut v["reasoning"])?;
                configuration_effort(&v)?;
            },
            "agent_message"=>{
                keys(&v,&["type","id","author","recipient","content"])?;
                nonempty(&v,"author")?;nonempty(&v,"recipient")?;
                if !v["content"].as_array().is_some_and(|a|a.iter().all(|part|match part["type"].as_str(){Some("input_text")=>part["text"].is_string(),Some("encrypted_content")=>part["encrypted_content"].as_str().is_some_and(|s|!s.is_empty()),_=>false})){return Err(invalid("agent_message 内容须为 input_text 或 encrypted_content。"));}
            },
            "video_metadata_call"|"video_read_call"|"video_metadata_call_output"|"video_read_call_output"=>{
                nonempty(&v,"call_id")?;
                super::video::validate_item(&v)?;
            },
            "computer_call"|"local_shell_call"|"shell_call"|"apply_patch_call"=>{
                keys(&v,&["type","id","call_id","status","action","actions","pending_safety_checks","operation","environment","caller"])?;
                if kind=="local_shell_call" && v["call_id"].is_null() {
                    nonempty(&v,"id")?;
                } else {nonempty(&v,"call_id")?;}
                if !super::client_actions::from_call(&v).is_some_and(|action|action.valid(&v)){
                    return Err(invalid("客户端操作历史格式无效。"));
                }
            },
            _ if super::client_actions::is_result(&v)=>{
                keys(&v,&["type","id","call_id","status","output","acknowledged_safety_checks","max_output_length","caller"])?;
                if kind=="local_shell_call_output" && v["call_id"].is_null(){nonempty(&v,"id")?;}else{nonempty(&v,"call_id")?;}
                super::client_actions::validate_result(&v)?;
            },
            "tool_search_call"=>{
                keys(&v,&["type","id","call_id","status","execution","arguments"])?;
                if !matches!(v["execution"].as_str(),Some("client"|"server")) || !v["arguments"].is_object(){return Err(invalid("tool_search_call 无效。"));}
                if v["execution"]=="client" { nonempty(&v,"call_id")?; }
            },
            "tool_search_output"=>{
                keys(&v,&["type","id","call_id","status","execution","tools"])?;
                if !matches!(v["execution"].as_str(),Some("client"|"server")) || !v["tools"].is_array(){return Err(invalid("tool_search_output 无效。"));}
                if v["execution"]=="client" { nonempty(&v,"call_id")?; }
                v["tools"]=super::tool_catalog::parse_owned(v["tools"].take())?.into();
                if v["status"].is_null(){v["status"]=json!("completed");}
            },
            "additional_tools"=>{
                keys(&v,&["type","id","role","tools"])?;
                if v["role"]!="developer" || !v["tools"].is_array(){return Err(invalid("additional_tools 必须包含 developer role 和 tools 数组。"));}
                optional_string(&v,"id")?;
                v["tools"]=super::tool_catalog::parse_owned(v["tools"].take())?.into();
            },
            "message"=>{
                keys(&v,&["type","id","role","content","status","phase"])?;
                let role=nonempty(&v,"role")?.to_owned();
                if !["user","assistant","system","developer"].contains(&role.as_str()){return Err(invalid("消息 role 无效。"));}
                let content=match v["content"].take() {
                    Value::String(text)=>{
                        let mut part=json!({"type":if role=="assistant"{"output_text"}else{"input_text"}});
                        part["text"]=Value::String(text);
                        vec![part]
                    }
                    Value::Array(parts)=>parts,
                    _=>return Err(invalid("消息 content 必须是文本或内容数组。")),
                };
                for p in &content{
                    if p.get("prompt_cache_breakpoint").is_some() {
                        return Err(invalid("当前原生 app-server 线路不支持 prompt_cache_breakpoint。请使用支持显式缓存断点的 Responses API Key 直连线路。"));
                    }
                    if p["type"]=="input_video_reference" {
                        if role!="user"{return Err(invalid("视频引用只能用于 user 消息。"));}
                        super::video::validate_reference(p)?;
                        continue;
                    }
                    if p["type"]=="input_audio" {
                        if role!="user"{return Err(invalid("音频只能作为 user 输入或工具结果。"));}
                        audio_part(p)?;
                        continue;
                    }
                    if p["type"]=="input_image" {
                        if role!="user"{return Err(invalid("图片只能作为 user 输入。"));}
                        keys(p,&["type","image_url","detail"])?;
                        crate::media::response_image(p["image_url"].as_str().ok_or_else(||invalid("图片内容无效。"))?)?;
                        if !p["detail"].is_null() && !["auto","low","high","original"].contains(&p["detail"].as_str().unwrap_or("")){return Err(invalid("图片 detail 无效。"));}
                        continue;
                    }
                    if !["input_text","output_text"].contains(&p["type"].as_str().unwrap_or("")) || !p["text"].is_string(){return Err(invalid("当前支持文本、内嵌图片和音频。视频请提供画面和音轨。"));}
                    keys(p,&["type","text","annotations","logprobs"])?;
                }
                // Native history drops system messages; caller instructions use developer.
                if role=="system" {v["role"]=json!("developer");}
                v["type"]=json!("message");v["content"]=Value::Array(content);
            },
            // Native FunctionCall keeps arguments as raw text. A client may be
            // replaying malformed model arguments together with its error result.
            "function_call"=>{keys(&v,&["type","id","call_id","name","namespace","arguments","status"])?;nonempty(&v,"name")?;if !v["namespace"].is_null(){nonempty(&v,"namespace")?;}nonempty(&v,"call_id")?;if !v["arguments"].is_string(){return Err(invalid("function_call.arguments 必须是字符串。"));}},
            "custom_tool_call"=>{keys(&v,&["type","id","call_id","name","namespace","input","status"])?;nonempty(&v,"name")?;if !v["namespace"].is_null(){nonempty(&v,"namespace")?;}nonempty(&v,"call_id")?;if !v["input"].is_string(){return Err(invalid("custom_tool_call.input 必须是字符串。"));}},
            "function_call_output"|"custom_tool_call_output"=>{keys(&v,&["type","id","call_id","name","namespace","output","status"])?;
                if kind=="function_call_output" && v["call_id"].is_null() {
                    // A named standalone tool output is history, never a callback reply.
                    nonempty(&v,"name")?;
                } else {nonempty(&v,"call_id")?;}
                optional_string(&v,"name")?;optional_string(&v,"namespace")?;tool_output(&v["output"])?;v.as_object_mut().unwrap().remove("status");},
            "web_search_call" => {
                keys(&v,&["type","id","status","action"])?;
                if !v["id"].is_null() { nonempty(&v,"id")?; }
                if v["status"]!="completed" { return Err(invalid("搜索历史必须已完成。")); }
            },
            "image_generation_call" => {
                keys(&v,&["type","id","status","result","revised_prompt"])?;
                if !v["id"].is_null() { nonempty(&v,"id")?; }
                if v["status"]!="completed" { return Err(invalid("生图历史必须已完成。")); }
                crate::media::generated_image(v["result"].as_str().ok_or_else(||invalid("生图结果无效。"))?)?;
            },
            "reasoning"=>{keys(&v,&["type","id","summary","content","encrypted_content","status"])?;if !v["summary"].is_array() || (!v["encrypted_content"].is_null()&&!v["encrypted_content"].is_string()){return Err(invalid("reasoning 条目无效。"));}validate_reasoning_content(&v["content"])?;v.as_object_mut().unwrap().remove("status");v.as_object_mut().unwrap().entry("encrypted_content").or_insert(Value::Null);},
            _=>return Err(invalid(&format!("不支持的 input 条目类型：{kind}")))
        }
        v.as_object_mut().unwrap().extend(provenance);
        Ok(v)
    }).collect()
}
// Some SDKs return the local_shell_call item ID instead of call_id.
// Resolve it only against this key's already combined transcript.
pub(super) fn resolve_local_ids(history: &mut [Value]) -> Result<()> {
    if !history.iter().any(|v| {
        matches!(
            v["type"].as_str(),
            Some("local_shell_call_output" | "local_shell_call")
        ) && v["call_id"].is_null()
    }) {
        return Ok(());
    }
    // Only synthesize the pair when an actual result uses the legacy item ID.
    let results: std::collections::HashSet<String> = history
        .iter()
        .filter(|v| v["type"] == "local_shell_call_output")
        .filter_map(|v| v["call_id"].as_str().or_else(|| v["id"].as_str()))
        .map(str::to_owned)
        .collect();
    let mut ids = HashMap::new();
    for v in history {
        if v["type"] == "local_shell_call"
            && v["call_id"].is_null()
            && results.contains(nonempty(v, "id")?)
        {
            v["call_id"] = v["id"].clone();
        }
        if v["type"] == "local_shell_call"
            && let Some(id) = v["id"].as_str()
        {
            if ids.insert(id.to_owned(), v["call_id"].clone()).is_some() {
                return Err(invalid("local_shell_call.id 重复。"));
            }
        } else if v["type"] == "local_shell_call_output" && v["call_id"].is_null() {
            let id = nonempty(v, "id")?;
            v["call_id"] = ids.get(id).cloned().unwrap_or_else(|| json!(id));
        }
    }
    Ok(())
}
pub(super) fn validate_history(history: &[Value]) -> Result<()> {
    let mut calls: HashMap<&str, (&Value, bool)> = HashMap::new();
    let mut videos = super::video::Reads::default();
    for v in history {
        match v["type"].as_str() {
            Some("function_call_output") if v["call_id"].is_null() => {
                nonempty(v, "name")?;
            }
            Some("local_shell_call") if v["call_id"].is_null() && v["status"] == "completed" => {
                nonempty(v, "id")?;
            }
            Some(
                "function_call"
                | "custom_tool_call"
                | "tool_search_call"
                | "computer_call"
                | "shell_call"
                | "local_shell_call"
                | "apply_patch_call"
                | "video_metadata_call"
                | "video_read_call",
            ) if v["execution"] != "server" => {
                let id = nonempty(v, "call_id")?;
                if calls.insert(id, (v, false)).is_some() {
                    return Err(invalid("工具调用 call_id 重复。"));
                }
                if matches!(
                    v["type"].as_str(),
                    Some("video_metadata_call" | "video_read_call")
                ) {
                    videos.push(id);
                }
            }
            Some(
                "function_call_output"
                | "custom_tool_call_output"
                | "tool_search_output"
                | "computer_call_output"
                | "shell_call_output"
                | "local_shell_call_output"
                | "apply_patch_call_output"
                | "video_metadata_call_output"
                | "video_read_call_output",
            ) if v["execution"] != "server" => {
                let (call, completed) = calls.get_mut(nonempty(v, "call_id")?).ok_or_else(|| invalid(
                    "工具结果缺少匹配类型的工具调用；请使用 previous_response_id 或回传完整历史。"))?;
                let kind = match v["type"].as_str().unwrap() {
                    "tool_search_output" => "tool_search_call",
                    output => output.strip_suffix("_output").unwrap(),
                };
                if kind == "computer_call" {
                    let acknowledged: std::collections::HashSet<_> =
                        v["acknowledged_safety_checks"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|a| a["id"].as_str())
                            .collect();
                    if call["pending_safety_checks"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|c| !c["id"].as_str().is_some_and(|s| acknowledged.contains(s)))
                    {
                        return Err(invalid("电脑操作缺少对应的安全确认。"));
                    }
                }
                if call["type"] != kind {
                    return Err(invalid("工具结果与调用类型不匹配。"));
                }
                if matches!(kind, "video_metadata_call" | "video_read_call") {
                    videos.complete(call, v)?;
                }
                if v["name"].as_str().is_some_and(|name| call["name"] != name)
                    || v["namespace"]
                        .as_str()
                        .is_some_and(|ns| call["namespace"].as_str().unwrap_or("functions") != ns)
                {
                    return Err(invalid("工具结果的 name/namespace 与原调用不匹配。"));
                }
                // Code-mode notify carries the public exec name; ordinary final
                // results omit it. Notifications may also arrive after a yield.
                let supplemental = kind == "custom_tool_call"
                    && call["name"] == "exec"
                    && call["namespace"] == "functions"
                    && v["name"] == "exec";
                if !supplemental {
                    if *completed {
                        return Err(invalid("工具调用的正式结果重复。"));
                    }
                    *completed = true;
                }
            }
            _ => {}
        }
    }
    if calls.values().any(|(_, completed)| !completed) {
        return Err(invalid("请提交全部待处理工具调用的结果。"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn client_search_result_requires_one_matching_search_call() {
        let call =
            json!({"type":"tool_search_call","execution":"client","call_id":"s","arguments":{}});
        let result =
            json!({"type":"tool_search_output","execution":"client","call_id":"s","tools":[]});
        assert!(validate_history(&[call.clone(), result.clone()]).is_ok());
        assert!(validate_history(&[call.clone(), result.clone(), result.clone()]).is_err());
        assert!(
            validate_history(&[
                call.clone(),
                json!({"type":"function_call_output","call_id":"s","output":"x"})
            ])
            .is_err()
        );
        let mut other = result.clone();
        other["call_id"] = json!("other");
        assert!(validate_history(&[call.clone(), other]).is_err());
        let mut server = result;
        server["execution"] = json!("server");
        assert!(validate_history(&[call, server]).is_err());
    }

    #[test]
    fn standalone_history_never_answers_a_pending_call() {
        let lone = json!({"type":"function_call_output","name":"clock","output":[{"type":"encrypted_content","encrypted_content":"fixture"}]});
        let input = json!([lone,{"type":"web_search_call","status":"completed","action":{"type":"search","query":"synthetic"}},
            {"type":"local_shell_call","id":"shell","status":"completed","action":{"type":"exec","command":["synthetic"]}},
            {"type":"image_generation_call","status":"completed","result":"iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAIAAACQkWg2AAAAFUlEQVR4nGNgYPhPIhrVMKph2GoAAJLb/wFh5Z4RAAAAAElFTkSuQmCC"}]);
        let request = Request::parse(json!({"model":"m","input":input})).unwrap();
        validate_history(&request.input).unwrap();
        let call = json!({"type":"function_call","name":"clock","call_id":"c","arguments":"{}"});
        assert!(validate_history(&[call.clone(), lone.clone()]).is_err());
        let mut paired = lone.clone();
        paired["call_id"] = json!("c");
        validate_history(&[call.clone(), lone, paired.clone()]).unwrap();
        assert!(validate_history(&[call, paired.clone(), paired]).is_err());
        for bad in [
            json!({"type":"function_call_output","output":"x"}),
            json!({"type":"function_call_output","name":"clock","output":[{"type":"encrypted_content","encrypted_content":""}]}),
        ] {
            assert!(Request::parse(json!({"model":"m","input":[bad]})).is_err());
        }
    }
    #[test]
    fn malformed_model_arguments_can_be_replayed_with_client_error() {
        let history = json!([
            {"type":"function_call","call_id":"bad_args","name":"echo","arguments":"{broken"},
            {"type":"function_call_output","call_id":"bad_args","output":"Tool arguments could not be parsed"}
        ]);
        let request = Request::parse(json!({"model":"m","input":history})).unwrap();
        validate_history(&request.input).unwrap();
        assert_eq!(request.input[0]["arguments"], "{broken");
        let mut invalid = history;
        invalid[0]["arguments"] = json!({});
        assert!(Request::parse(json!({"model":"m","input":invalid})).is_err());
    }
    #[test]
    fn code_mode_notifications_are_supplemental_and_identity_checked() {
        let call = json!({"type":"custom_tool_call","namespace":"functions","name":"exec","call_id":"c","input":"notify('progress')"});
        let note = json!({"type":"custom_tool_call_output","name":"exec","call_id":"c","output":"progress"});
        let done = json!({"type":"custom_tool_call_output","call_id":"c","output":"finished"});
        assert!(validate_history(&[call.clone(), note.clone()]).is_err());
        assert!(
            validate_history(&[
                call.clone(),
                note.clone(),
                note.clone(),
                done.clone(),
                note.clone()
            ])
            .is_ok()
        );
        assert!(validate_history(&[call.clone(), done.clone(), done]).is_err());
        let mut bad = note.clone();
        bad["name"] = json!("other");
        assert!(validate_history(&[call, bad]).is_err());
        assert!(validate_history(&[note]).is_err());
    }
    #[test]
    fn native_turn_allows_only_the_protocol_turn_marker() {
        let turn = json!({
            "request_kind":"turn", "user_id":"private", "email":"private", "unknown":"private",
            "installation_id":"client", "installationId":"client", "X-Codex-Installation-Id":"client",
            "device_id":"client", "deviceId":"client", "device-id":"client", "X-Device-ID":"client",
            "x-codex-device-id":"client", "oai-device-id":"client", " DEVICE_ID ":"client",
            "session_id":"local", "thread_id":"local", "turn_id":"local", "window_id":"local",
            "x-codex-window-id":"local", "root_turn_id":"root", "custom_tag":"ok",
            "device_type":"desktop", "non_string":123
        });
        let request = Request::parse(json!({
            "model":"m", "input":"hi", "client_metadata":{
                "x-codex-installation-id":"client", "x-codex-turn-metadata":turn.to_string()
            }
        }))
        .unwrap();
        let mut params = json!({});
        request.apply_turn(&mut params);
        assert_eq!(
            params["responsesapiClientMetadata"],
            json!({"request_kind":"turn"})
        );
    }

    #[test]
    fn arbitrary_request_kind_is_not_a_turn_marker() {
        for kind in [
            json!("turn-private"),
            json!({"user_id":"private"}),
            json!(123),
        ] {
            let request = Request::parse(json!({
                "model":"m", "input":"hi", "client_metadata":{
                    "x-codex-turn-metadata": json!({"request_kind":kind}).to_string()
                }
            }))
            .unwrap();
            let mut params = json!({});
            request.apply_turn(&mut params);
            assert!(params.get("responsesapiClientMetadata").is_none());
        }
    }

    #[test]
    fn arbitrary_turn_entries_are_omitted_and_cyber_is_explicit() {
        let request=Request::parse(json!({"model":"m","input":"hi","access_programs":{"cyber":"daybreak_blue"},"client_metadata":{"secret":"MUST_NOT_COPY","x-codex-turn-metadata":"{\"session_id\":\"spoof\",\"custom_tag\":\"ok\"}"},"max_output_tokens":5})).unwrap();
        let mut params = json!({});
        request.apply_turn(&mut params);
        assert_eq!(params["cyberAccessProgram"], "daybreakBlue");
        assert!(params.get("responsesapiClientMetadata").is_none());
        assert!(
            !serde_json::to_string(&request.parameter_handling)
                .unwrap()
                .contains("MUST_NOT_COPY")
        );
        assert!(
            request
                .parameter_handling
                .iter()
                .any(|n| n["path"] == "max_output_tokens" && n["action"] == "ignored")
        );
    }
    #[test]
    fn custom_history_requires_matching_call_type_and_all_results() {
        let call =
            json!({"type":"custom_tool_call","name":"exec","call_id":"c","input":"line\ntext"});
        let output = json!({"type":"custom_tool_call_output","call_id":"c","output":"real result"});
        assert!(validate_history(&[call.clone(), output.clone()]).is_ok());
        assert!(validate_history(std::slice::from_ref(&call)).is_err());
        assert!(
            validate_history(&[
                call.clone(),
                json!({"type":"function_call_output","call_id":"c","output":"wrong type"})
            ])
            .is_err()
        );
        assert!(validate_history(&[call.clone(), call, output]).is_err());
    }

    #[test]
    fn reasoning_history_accepts_official_content_variants() {
        let request = Request::parse(json!({
            "model": "m",
            "input": [{
                "type": "reasoning",
                "id": "r",
                "summary": [],
                "content": [
                    {"type": "reasoning_text", "text": "native reasoning"},
                    {"type": "text", "text": "provider text"}
                ]
            }]
        }))
        .unwrap();
        assert_eq!(request.input[0]["content"][0]["type"], "reasoning_text");
        assert_eq!(request.input[0]["content"][1]["text"], "provider text");
    }

    #[test]
    fn reasoning_history_rejects_malformed_content() {
        let error = match Request::parse(json!({
            "model": "m",
            "input": [{
                "type": "reasoning",
                "summary": [],
                "content": [{"type": "unknown", "text": "bad"}]
            }]
        })) {
            Ok(_) => panic!("malformed reasoning content must be rejected"),
            Err(error) => error,
        };
        assert!(error.message.contains("reasoning.content"));
    }

    #[test]
    fn tool_outputs_preserve_official_identity_fields() {
        let request = Request::parse(json!({
            "model": "m",
            "input": [
                {"type": "function_call", "call_id": "call", "name": "exec", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "call", "name": "exec", "namespace": "functions", "output": "done"}
            ]
        }))
        .unwrap();
        assert_eq!(request.input[1]["name"], "exec");
        assert_eq!(request.input[1]["namespace"], "functions");
    }
}

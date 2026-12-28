use super::Request;
use crate::{
    error::{Error, Result},
    streaming::{StreamSummary, Usage},
};
use serde_json::{Value, json};
use std::collections::HashMap;
use tokio::time::Instant;

mod calls;
mod images;
mod message;
mod native;
mod reasoning;
mod search;
mod usage;

use native::Tool;

pub(super) struct Output {
    pub(super) model_started_at: Option<u64>,
    pub(super) last_progress_at: Instant,
    response_model: Option<String>,
    response: Value,
    sequence: u64,
    items: Vec<Value>,
    positions: HashMap<String, usize>,
    finished: std::collections::HashSet<String>,
    call_ids: std::collections::HashSet<String>,
    // Only a fully parsed, registered exec envelope can be reported back to
    // its own native callback. Never retain the rejected payload here.
    pub(super) rejected_exec: Option<(String, [u8; 32])>,
    native_calls: HashMap<String, native::Call>,
    usage: Option<Usage>,
    usage_by_response: HashMap<String, Usage>,
    client_usage: usage::ClientUsage,
    calls: bool,
    custom_requires_history: bool,
    bytes: usize,
    deltas: u32,
    first: Option<u64>,
    first_model_activity: Option<u64>,
    json_object: bool,
    guardian: Option<&'static super::guardian::Contract>,
    incomplete: bool,
    interrupted: bool,
}

fn protocol() -> Error {
    Error::new("UPSTREAM_INVALID_RESPONSE", "原生输出条目无效或不完整。")
}
pub(super) fn opaque_fields(raw: &Value, item: &mut Value) {
    for key in [
        "encrypted_content",
        "encrypted_function_args",
        "internal_chat_message_metadata_passthrough",
        "agent",
    ] {
        if let Some(value) = raw.get(key) {
            item[key] = value.clone();
        }
    }
}
impl Output {
    pub fn new(r: &Request) -> Self {
        let guardian = r.guardian_contract();
        Self {
            model_started_at: None,
            last_progress_at: Instant::now(),
            response_model: None,
            response: json!({"id":format!("resp_{}",uuid::Uuid::new_v4().simple()),"object":"response","created_at":crate::now_ms()/1000,"completed_at":null,"status":"in_progress","error":null,"incomplete_details":null,"model":r.model,"output":[],"instructions":r.instructions,"tools":r.declared_tools(),"tool_choice":r.tool_choice,"parallel_tool_calls":r.parallel_tool_calls.unwrap_or(true),"previous_response_id":r.previous,"store":r.store,"reasoning":r.reasoning,"text":r.text,"metadata":r.metadata,"usage":null,"background":false,"max_output_tokens":null,"temperature":null,"top_p":null,"truncation":"disabled"}),
            sequence: 0,
            items: vec![],
            positions: HashMap::new(),
            finished: Default::default(),
            call_ids: Default::default(),
            rejected_exec: None,
            native_calls: Default::default(),
            usage: None,
            usage_by_response: HashMap::new(),
            client_usage: usage::ClientUsage::new(r),
            calls: false,
            custom_requires_history: false,
            bytes: 0,
            deltas: 0,
            first: None,
            first_model_activity: None,
            json_object: r.json_object() || guardian.is_some(),
            guardian,
            incomplete: false,
            interrupted: false,
        }
    }
    // The first visible output is also the fallback when app-server sends
    // no earlier activity. Only visible output advances the idle deadline.
    fn record_output(&mut self) {
        self.first.get_or_insert_with(crate::now_ms);
        self.last_progress_at = Instant::now();
    }
    pub(super) fn record_model_activity(&mut self) {
        if self.first.is_none() {
            self.first_model_activity.get_or_insert_with(crate::now_ms);
        }
    }
    // The collector already excludes foreign threads/turns. Timing-only
    // events still need an explicit turn and must never emit client data.
    fn observe_activity(&mut self, method: &str, p: &Value, request: &Request) {
        if self.first.is_some()
            || self.first_model_activity.is_some()
            || p["turnId"].as_str().is_none_or(str::is_empty)
        {
            return;
        }
        let item = &p["item"];
        let active = match method {
            "item/started" if item["id"].as_str().is_some_and(|id| !id.is_empty()) => {
                match item["type"].as_str() {
                    Some("reasoning" | "agentMessage") => true,
                    Some("webSearch" | "imageGeneration") => {
                        let kind = if item["type"] == "webSearch" {
                            "web_search"
                        } else {
                            "image_generation"
                        };
                        request.tool_choice != "none"
                            && request.tools.iter().any(|t| t["type"] == kind)
                    }
                    // Dynamic callbacks and raw tool items are counted only
                    // after the normal registration and payload checks.
                    _ => false,
                }
            }
            // Reasoning text is private, and JSON output is buffered pending validation.
            "item/reasoning/textDelta" | "item/agentMessage/delta" => {
                (method == "item/reasoning/textDelta" || self.json_object)
                    && p["itemId"].as_str().is_some_and(|id| !id.is_empty())
                    && p["delta"].as_str().is_some_and(|text| !text.is_empty())
            }
            _ => false,
        };
        if active {
            self.record_model_activity();
        }
    }
    fn event(&mut self, mut v: Value) -> Value {
        v["sequence_number"] = self.sequence.into();
        self.sequence += 1;
        v
    }
    fn call_id<'a>(&mut self, raw: &'a Value) -> Result<&'a str> {
        let id = raw["call_id"]
            .as_str()
            .filter(|id| !id.is_empty() && id.len() <= 256)
            .ok_or_else(|| {
                Error::new(
                    "UPSTREAM_INVALID_RESPONSE",
                    "原生工具调用的 call_id 缺失或无效。",
                )
            })?;
        if !self.call_ids.insert(id.to_owned()) {
            return Err(Error::new(
                "UPSTREAM_INVALID_RESPONSE",
                "原生返回了重复的工具调用 call_id。",
            ));
        }
        Ok(id)
    }
    fn client_call_id<'a>(&mut self, raw: &'a Value) -> Result<&'a str> {
        // Hosted tools share the ID space but do not need a client reply.
        if self.response["parallel_tool_calls"] == false && self.calls {
            return Err(Error::new(
                "UPSTREAM_INVALID_RESPONSE",
                "parallel_tool_calls=false 时模型返回多个客户端调用，已阻止额外调用。",
            ));
        }
        self.call_id(raw)
    }
    pub(super) fn record_prefix_usage(&mut self, usage: Option<Usage>) {
        self.usage = usage;
        self.native_compaction();
    }
    pub(super) fn native_compaction(&mut self) {
        self.client_usage.native_compaction();
    }
    pub fn created(&mut self) -> Vec<Value> {
        vec![
            self.event(json!({"type":"response.created","response":self.response})),
            self.event(json!({"type":"response.in_progress","response":self.response})),
        ]
    }
    // A queued input and a model output share the raw item ID namespace.
    pub(super) fn register_finished(&mut self, raw: &Value) -> Result<String> {
        let id = raw["id"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("item_{}", uuid::Uuid::new_v4().simple()));
        if id.is_empty() || id.len() > 256 || !self.finished.insert(id.clone()) {
            return Err(protocol());
        }
        Ok(id)
    }
    pub fn consume(&mut self, e: &Value, r: &Request) -> Result<Vec<Value>> {
        let p = &e["params"];
        let mut out = vec![];
        let method = e["method"].as_str().unwrap_or("");
        self.observe_activity(method, p, r);
        match method {
            "item/started" | "item/completed" if p["item"]["type"] == "contextCompaction" => {
                self.native_compaction();
            }
            "thread/compacted" => self.native_compaction(),
            "turn/completed"
                if p["turn"]["status"] == "completed" && self.has_pending_native_tools() =>
            {
                return Err(Error::new(
                    "UPSTREAM_TOOL_FAILED",
                    "原生搜索或生图工具未返回完整执行结果，未重发请求。",
                ));
            }
            "item/completed" if p["item"]["type"] == "webSearch" => {
                self.native_completed(Tool::Search, &p["item"], &mut out)?;
            }
            "item/completed" if p["item"]["type"] == "imageGeneration" => {
                self.native_completed(Tool::Image, &p["item"], &mut out)?;
            }
            "item/reasoning/summaryTextDelta" => {
                self.consume_reasoning_delta(p, &mut out)?;
            }
            "item/agentMessage/delta" => {
                // JSON mode validates a complete native message before releasing
                // any of its text. Incomplete/unparseable output is never a
                // successful JSON response, in either HTTP or SSE mode.
                if self.json_object {
                    return Ok(out);
                }
                self.consume_message_delta(p, &mut out)?;
            }
            "rawResponseItem/completed" => {
                let raw = &p["item"];
                let kind = raw["type"].as_str().ok_or_else(protocol)?;
                if matches!(
                    kind,
                    "function_call"
                        | "custom_tool_call"
                        | "tool_search_call"
                        | "tool_search_output"
                ) && !raw["status"].is_null()
                    && !matches!(raw["status"].as_str(), Some("completed" | "incomplete"))
                {
                    return Err(Error::new(
                        "UPSTREAM_INVALID_RESPONSE",
                        &format!("原生 {kind} 的 status 无效或未完成，未交付执行。"),
                    ));
                }
                self.incomplete |= raw["status"] == "incomplete";
                let id = self.register_finished(raw)?;
                // A distinct model output starts a new accounting interval.
                // Some compatible upstreams reuse the response ID after a
                // hosted tool executes. Its local result alone is not a step.
                if matches!(
                    kind,
                    "function_call"
                        | "custom_tool_call"
                        | "tool_search_call"
                        | "web_search_call"
                        | "image_generation_call"
                        | "reasoning"
                        | "agent_message"
                        | "compaction"
                        | "context_compaction"
                ) || (kind == "message" && raw["role"] == "assistant")
                {
                    self.usage_by_response.clear();
                    self.client_usage.model_step(None);
                }
                match kind {
                    "additional_tools" | "configuration_update" => return Ok(out),
                    "compaction" | "context_compaction" | "agent_message" | "tool_search_call"
                    | "tool_search_output" => {
                        let mut item = if kind.starts_with("tool_search") {
                            self.search_item(raw, kind, r)?
                        } else {
                            raw.clone()
                        };
                        let i = self.items.len();
                        item["id"] = json!(id);
                        self.bytes += crate::media::json_size(&item)?;
                        self.calls |= kind == "tool_search_call" && raw["execution"] == "client";
                        out.push(self.event(json!({"type":"response.output_item.added","output_index":i,"item":item})));
                        out.push(self.event(json!({"type":"response.output_item.done","output_index":i,"item":item})));
                        self.items.push(item);
                    }
                    "message" => {
                        if raw["role"] != "assistant" {
                            return Ok(out);
                        }
                        if self.json_object && raw["phase"] == "commentary" {
                            return Ok(out);
                        }
                        self.finish_message(raw, &id, &mut out)?;
                    }
                    "function_call" | "custom_tool_call" => {
                        if kind == "function_call"
                            && let Some(tool) = Tool::requested(raw, r)
                        {
                            self.native_started(tool, raw, r, &mut out)?;
                            return Ok(out);
                        }
                        self.client_call(raw, kind, id, r, &mut out)?;
                    }
                    "function_call_output"
                        if raw["call_id"]
                            .as_str()
                            .is_some_and(|id| self.native_calls.contains_key(id)) =>
                    {
                        self.native_output(raw, &mut out)?;
                    }
                    "web_search_call" | "image_generation_call" => {
                        let tool = if kind == "web_search_call" {
                            "web_search"
                        } else {
                            "image_generation"
                        };
                        if r.tool_choice == "none" || !r.tools.iter().any(|t| t["type"] == tool) {
                            return Err(super::tool_catalog::scope_error(
                                "原生执行了未请求的服务端工具。",
                                None,
                                tool,
                            ));
                        }
                        if raw["status"] != "completed" {
                            return Err(Error::new(
                                "UPSTREAM_TOOL_FAILED",
                                "原生服务端工具未完成。",
                            ));
                        }
                        let i = self.items.len();
                        let mut item = raw.clone();
                        item["id"] = id.clone().into();
                        if tool == "image_generation" {
                            let result = raw["result"].as_str().ok_or_else(protocol)?;
                            crate::media::generated_image(result)?;
                        }
                        self.bytes += crate::media::json_size(&item)?;
                        let mut initial = item.clone();
                        initial["status"] = json!("in_progress");
                        if tool == "image_generation" {
                            initial["result"] = Value::Null;
                        }
                        out.push(self.event(json!({"type":"response.output_item.added","output_index":i,"item":initial})));
                        out.push(self.event(json!({"type":"response.output_item.done","output_index":i,"item":item})));
                        self.items.push(item);
                    }
                    "reasoning" => self.finish_reasoning(raw, &id, &mut out)?,
                    _ => {
                        return Err(Error::new(
                            "NATIVE_OUTPUT_UNSUPPORTED",
                            &format!("原生后端生成了当前 Responses 接口不支持的条目类型：{kind}。"),
                        ));
                    }
                }
                // Native tool calls can be the only output of a successful turn.
                // Count their validated output even when no text delta was emitted.
                if matches!(
                    kind,
                    "function_call"
                        | "custom_tool_call"
                        | "tool_search_call"
                        | "tool_search_output"
                        | "web_search_call"
                        | "image_generation_call"
                ) {
                    self.record_output();
                }
            }
            "model/rerouted" => {
                if let Some(model) = crate::streaming::reported_model(&p["toModel"]) {
                    self.response_model = Some(model);
                }
            }
            "rawResponse/completed" if p["usage"].is_null() => {
                if !p["responseId"]
                    .as_str()
                    .is_some_and(|id| self.usage_by_response.contains_key(id))
                {
                    self.client_usage.model_step(None);
                }
            }
            "rawResponse/completed" => {
                let u = Usage::parse(&p["usage"])?;
                // Without new model output, repeated completions for one
                // response must agree and contribute usage only once.
                if let Some(id) = p["responseId"].as_str().filter(|id| !id.is_empty()) {
                    if let Some(previous) = self.usage_by_response.get(id) {
                        if previous != &u {
                            return Err(protocol());
                        }
                        return Ok(out);
                    }
                    self.usage_by_response.insert(id.to_owned(), u.clone());
                }
                self.client_usage.model_step(Some(&u));
                if let Some(total) = &mut self.usage {
                    total.accumulate(u)?;
                } else {
                    self.usage = Some(u);
                }
            }
            _ => {}
        }
        Ok(out)
    }
    pub fn has_calls(&self) -> bool {
        self.calls
    }
    pub fn can_retain_tools(&self) -> bool {
        // A raw custom call has no function callback. A normalized one has a
        // different argument digest. Neither can safely park a live callback.
        !self.custom_requires_history
            && !self.incomplete
            && !self.has_pending_native_tools()
            && super::continuation::eligible(&self.items)
    }
    pub fn items(&self) -> &[Value] {
        &self.items
    }
    pub fn interrupted(&mut self) {
        self.incomplete = true;
        self.interrupted = true;
        self.items.retain(|item| {
            item["id"]
                .as_str()
                .is_some_and(|id| self.finished.contains(id))
                && item["status"] != "incomplete"
                && item["status"] != "in_progress"
        });
        self.response["incomplete_details"] = json!({"reason":"interrupted"});
    }
    pub fn failed(&mut self, error: &Error) -> Value {
        self.response["output"] = json!(self.items);
        self.response["status"] = json!("failed");
        self.response["error"] = json!({"code":error.code,"message":error.message});
        if let Some(usage) = &self.usage {
            self.response["usage"] = usage.responses();
        }
        let mut event = json!({"type":"response.failed"});
        event["response"] = self.response.take();
        self.event(event)
    }
    pub fn validate_completed(&self) -> Result<()> {
        if !self.interrupted && self.has_pending_native_tools() {
            return Err(Error::new(
                "UPSTREAM_TOOL_FAILED",
                "原生搜索或生图工具未返回完整执行结果，未重发请求。",
            ));
        }
        if (!self.interrupted && self.items.is_empty())
            || self.items.iter().any(|v| v["status"] == "in_progress")
        {
            return Err(protocol());
        }
        if !self.interrupted
            && !self.incomplete
            && (self.response["tool_choice"] == "required"
                || self.response["tool_choice"].is_object())
            && !self.calls
            && !self.items.iter().any(|v| {
                matches!(
                    v["type"].as_str(),
                    Some("web_search_call" | "image_generation_call" | "tool_search_call")
                )
            })
        {
            return Err(Error::new(
                "UPSTREAM_INVALID_RESPONSE",
                "模型未返回 tool_choice 要求的工具调用，未自动重试。",
            ));
        }
        if self.json_object && !self.interrupted {
            let messages = self.items.iter().filter(|v| v["type"] == "message").count();
            if messages > 1 || (!self.calls && messages != 1) {
                return Err(Error::new(
                    "UPSTREAM_INVALID_RESPONSE",
                    "JSON 模式必须返回一个完整对象，或返回待调用的函数。",
                ));
            }
        }
        Ok(())
    }
    pub fn completed(&mut self) -> Result<Value> {
        self.validate_completed()?;
        self.response["output"] = Value::Array(std::mem::take(&mut self.items));
        self.response["status"] = json!(if self.incomplete {
            "incomplete"
        } else {
            "completed"
        });
        self.response["completed_at"] = json!(crate::now_ms() / 1000);
        self.response["usage"] = self
            .client_usage
            .response(self.usage.as_ref(), self.incomplete);
        let mut event =
            json!({"type":if self.incomplete {"response.incomplete"}else{"response.completed"}});
        event["response"] = self.response.take();
        Ok(self.event(event))
    }
    pub fn summary(&self, thread: &str, turn: &str) -> Result<StreamSummary> {
        Ok(StreamSummary {
            model_started_at: self.model_started_at,
            first_model_activity_at: self.first_model_activity,
            response_model: self.response_model.clone(),
            response_service_tier: None,
            thread_id: thread.into(),
            turn_id: turn.into(),
            item_ids: self
                .items
                .iter()
                .filter_map(|v| v["id"].as_str().map(str::to_owned))
                .collect(),
            outcome: if self.incomplete {
                "incomplete"
            } else {
                "completed"
            }
            .into(),
            native_status: Some(
                if self.interrupted {
                    "interrupted"
                } else if self.incomplete {
                    "incomplete"
                } else {
                    "completed"
                }
                .into(),
            ),
            error_code: self.incomplete.then(|| {
                if self.interrupted {
                    "REQUEST_INTERRUPTED"
                } else {
                    "UPSTREAM_INCOMPLETE"
                }
                .into()
            }),
            retry_after: None,
            error_message: None,
            delta_count: self.deltas,
            text_bytes: self.bytes,
            first_delta_at: self.first,
            usage: self.usage.clone(),
            interrupt_acknowledged: self.interrupted,
            cleanup_confirmed: true,
        })
    }
}

#[cfg(test)]
mod tests;

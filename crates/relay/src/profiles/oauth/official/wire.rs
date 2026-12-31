//! The local transcript is also used for authorization and continuation matching.
//! Project it only at serialization, without modifying its items or cursor offsets.
use crate::profiles::outbound::responses::Envelope;
use serde::{Serialize, Serializer, ser::SerializeMap};
use serde_json::Value;
mod layout;
pub(in crate::profiles) use layout::Layout;

fn client_tool(tool: &Value) -> bool {
    matches!(tool["type"].as_str(), Some("function" | "custom")) && tool["execution"] != "server"
}

pub(super) fn client_catalog(tools: &[Value]) -> bool {
    tools.iter().all(|tool| {
        client_tool(tool)
            || matches!(
                tool["type"].as_str(),
                Some("web_search" | "image_generation")
            )
            || (tool["type"] == "tool_search" && tool["execution"] == "client")
            || (matches!(
                tool["type"].as_str(),
                Some("computer" | "computer_use_preview" | "local_shell" | "shell" | "apply_patch")
            ) && tool["execution"] != "server"
                && (tool["type"] != "shell" || tool["environment"]["type"] == "local"))
            || (tool["type"] == "video_read" && tool["execution"] == "client")
            || (tool["type"] == "namespace"
                && tool["execution"] != "server"
                && tool["tools"]
                    .as_array()
                    .is_some_and(|members| !members.is_empty() && members.iter().all(client_tool)))
    })
}

fn control(item: &Value) -> bool {
    matches!(
        item["type"].as_str(),
        Some("additional_tools" | "configuration_update")
    )
}

pub(super) fn has_input(history: &[Value]) -> bool {
    history.iter().any(|item| !control(item))
}

// Request::parse has already validated the complete inline media and detail.
fn media(part: &Value) -> bool {
    match part["type"].as_str() {
        Some("input_image") => part["image_url"]
            .as_str()
            .is_some_and(|v| v.starts_with("data:image/")),
        Some("input_audio") => part["audio_url"]
            .as_str()
            .is_some_and(|v| v.starts_with("data:audio/")),
        _ => false,
    }
}

pub(in crate::profiles) fn valid_encryption(item: &Value) -> bool {
    let args = &item["encrypted_function_args"];
    let cipher = &item["encrypted_content"];
    let nonempty = |v: &Value| v.as_str().is_some_and(|s| !s.is_empty());
    let args_valid = args.is_null()
        || (item["type"] == "function_call"
            && args.as_array().is_some_and(|a| a.iter().all(nonempty)));
    let cipher_valid = cipher.is_null()
        || (nonempty(cipher)
            && (carries_cipher(item)
                || matches!(
                    item["type"].as_str(),
                    Some("reasoning" | "compaction" | "context_compaction")
                )));
    args_valid && cipher_valid
}

pub(super) fn supported(item: &Value) -> bool {
    if item["execution"] == "server" {
        return false;
    }
    match item["type"].as_str() {
        Some("configuration_update") => item["reasoning"]["effort"]
            .as_str()
            .is_some_and(crate::responses::valid_effort),
        Some("additional_tools") => {
            item["role"] == "developer"
                && item["tools"].as_array().is_some_and(|v| client_catalog(v))
        }
        Some("agent_message") => {
            item["author"].is_string()
                && item["recipient"].is_string()
                && item["content"].as_array().is_some_and(|parts| {
                    parts.iter().all(|part| match part["type"].as_str() {
                        Some("input_text") => part["text"].is_string(),
                        Some("encrypted_content") => part["encrypted_content"]
                            .as_str()
                            .is_some_and(|v| !v.is_empty()),
                        _ => false,
                    })
                })
        }
        Some("message") => item["content"].as_array().is_some_and(|parts| {
            parts.iter().all(|part| {
                matches!(part["type"].as_str(), Some("input_text" | "output_text"))
                    && part["text"].is_string()
                    || (item["role"] == "user"
                        && (media(part)
                            || (part["type"] == "input_video_reference"
                                && part["execution"] == "client")))
            })
        }),
        Some("video_metadata_call" | "video_read_call" | "video_read_call_output") => {
            item["execution"] == "client"
        }
        Some("video_metadata_call_output") => true,
        Some("compaction" | "context_compaction") => item["encrypted_content"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        Some("web_search_call") => item["status"] == "completed" && item["action"].is_object(),
        Some("tool_search_call") => item["execution"] == "client",
        Some("tool_search_output") => {
            item["execution"] == "client"
                && item["tools"].as_array().is_some_and(|a| {
                    client_catalog(a) && !a.iter().any(|t| t["type"] == "video_read")
                })
        }
        Some(
            "computer_call"
            | "computer_call_output"
            | "apply_patch_call"
            | "apply_patch_call_output"
            | "local_shell_call"
            | "local_shell_call_output"
            | "shell_call"
            | "shell_call_output",
        ) => {
            item["call_id"].is_string()
                && (item["environment"].is_null() || item["environment"]["type"] == "local")
        }
        Some("image_generation_call") => {
            item["status"] == "completed"
                && item["result"].is_string()
                && (item["revised_prompt"].is_null() || item["revised_prompt"].is_string())
        }
        Some("reasoning") => item["summary"].as_array().is_some_and(|parts| {
            parts.iter().all(|part| {
                matches!(part["type"].as_str(), Some("summary_text" | "text"))
                    && part["text"].is_string()
            })
        }),
        Some("function_call" | "custom_tool_call") => true,
        Some("function_call_output" | "custom_tool_call_output") => {
            item["output"].is_string()
                || item["output"].as_array().is_some_and(|parts| {
                    parts.iter().all(|part| {
                        matches!(
                            part["type"].as_str(),
                            Some("input_text" | "encrypted_content")
                        ) || media(part)
                    })
                })
        }
        _ => false,
    }
}

// Only variants whose pinned ResponseItem has an opaque payload may forward it.
fn carries_cipher(item: &Value) -> bool {
    matches!(
        item["type"].as_str(),
        Some(
            "message"
                | "function_call"
                | "custom_tool_call"
                | "local_shell_call"
                | "tool_search_call"
                | "image_generation_call"
                | "web_search_call"
        )
    )
}

// Only a selector, never arbitrary fields attached to a named choice.
pub(super) fn choice(choice: &Value) -> Value {
    if choice["type"] == "video_read" {
        return serde_json::json!({"type":"function","name":super::video::NAME});
    }
    if !choice.is_object() {
        return choice.clone();
    }
    Value::Object(
        ["type", "name", "namespace"]
            .into_iter()
            .filter_map(|k| {
                choice
                    .get(k)
                    .filter(|v| v.is_string())
                    .map(|v| (k.to_owned(), v.clone()))
            })
            .collect(),
    )
}

pub(super) fn validate_hosted(item: &Value) -> super::Result<()> {
    match item["type"].as_str() {
        Some("image_generation_call" | "web_search_call")
            if item["status"] == "failed" || !item["error"].is_null() =>
        {
            Err(crate::error::Error::new(
                "UPSTREAM_REQUEST_FAILED",
                "上游托管工具执行失败。",
            ))
        }
        Some("image_generation_call") if item["status"] == "completed" => {
            crate::media::generated_image(item["result"].as_str().ok_or_else(super::invalid)?)
                .map(|_| ())
                .map_err(|_| super::invalid())
        }
        _ => Ok(()),
    }
}

// SIWC accepts ungrouped client tools as an additional_tools input item.
// Serialize it before the projected transcript without copying media/history.
pub(super) struct PlanInput<'a>(
    pub(super) &'a [Value],
    pub(super) &'a crate::responses::Request,
    pub(super) Option<Value>,
);
impl Serialize for PlanInput<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(None)?;
        if let Some(catalog) = &self.2 {
            seq.serialize_element(&crate::profiles::responses_wire::WireItem(catalog))?;
        }
        for item in self
            .0
            .iter()
            .filter(|i| !control(i) && self.1.omitted.keep(i))
        {
            seq.serialize_element(&Item(item, false))?;
        }
        seq.end()
    }
}

// A verified Lite prefix has its catalog inline. Only allow the catalog
// reconstructed from registered client functions and bounded effort updates.
// All other items use the normal outgoing field allowlist, including media.
pub(super) struct ForkInput<'a>(pub(super) Vec<std::borrow::Cow<'a, Value>>);
impl Serialize for ForkInput<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for item in &self.0 {
            match item["type"].as_str() {
                Some("additional_tools") => {
                    seq.serialize_element(&crate::profiles::responses_wire::WireItem(item))?;
                }
                Some("configuration_update") => {
                    let effort = &item["reasoning"]["effort"];
                    seq.serialize_element(&serde_json::json!({
                        "type":"configuration_update", "reasoning":{"effort":effort}
                    }))?;
                }
                _ => seq.serialize_element(&Item(item, false))?,
            }
        }
        seq.end()
    }
}

pub(super) enum RequestInput<'a> {
    Standard(Input<'a>),
    NativeFork(&'a ForkInput<'a>),
}
impl Serialize for RequestInput<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Standard(input) => input.serialize(serializer),
            Self::NativeFork(input) => input.serialize(serializer),
        }
    }
}

#[derive(Default)]
pub(super) struct Input<'a> {
    pub(super) items: &'a [Value],
    pub(super) request: Option<&'a crate::responses::Request>,
    pub(super) layout: Layout<'a>,
    pub(super) delta: bool,
}
impl Serialize for Input<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let items = self
            .items
            .iter()
            .filter(|item| self.request.is_none_or(|r| r.omitted.keep(item)));
        self.layout.write(items, self.delta, serializer)
    }
}

// Location alignment and cross-account omissions are applied before serialization.
pub(in crate::profiles) struct CompactBody<'a> {
    pub(in crate::profiles) options: &'a Value,
    pub(in crate::profiles) input: &'a [std::borrow::Cow<'a, Value>],
    pub(in crate::profiles) layout: Layout<'a>,
}

impl Serialize for CompactBody<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        crate::profiles::responses_wire::Body::http(
            self.options,
            CompactInput(self.input, self.layout),
        )
        .serialize(serializer)
    }
}
struct CompactInput<'a>(&'a [std::borrow::Cow<'a, Value>], Layout<'a>);
impl Serialize for CompactInput<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.1
            .write(self.0.iter().map(|item| item.as_ref()), false, serializer)
    }
}

struct Item<'a>(&'a Value, bool);
impl Serialize for Item<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if crate::profiles::responses_wire::has_media(self.0) {
            return FilteredItem(self.0, self.1).serialize(serializer);
        }
        // Even a lossless protocol conversion must not bypass B's field allowlist.
        // Keep a single projected item in memory, never a second transcript.
        let projected = serde_json::to_value(FilteredItem(self.0, self.1))
            .map_err(serde::ser::Error::custom)?;
        crate::profiles::responses_wire::WireItem(&projected).serialize(serializer)
    }
}
struct FilteredItem<'a>(&'a Value, bool);
impl Serialize for FilteredItem<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let item = self.0;
        let mut map = serializer.serialize_map(None)?;
        // Keep call_id for tool correlation, not client-generated item IDs, agent
        // provenance, annotations, or opaque chat-message metadata passthrough.
        let fields: &[&str] = match item["type"].as_str() {
            Some("video_metadata_call" | "video_read_call") => {
                map.serialize_entry("type", "function_call")?;
                map.serialize_entry("name", super::video::NAME)?;
                map.serialize_entry("call_id", &item["call_id"])?;
                map.serialize_entry(
                    "arguments",
                    &crate::responses::video::arguments(item).to_string(),
                )?;
                return map.end();
            }
            Some("video_metadata_call_output" | "video_read_call_output") => {
                map.serialize_entry("type", "function_call_output")?;
                map.serialize_entry("call_id", &item["call_id"])?;
                map.serialize_entry("output", &crate::responses::video::content(&item["output"]))?;
                return map.end();
            }
            Some("compaction_trigger") => &[],
            Some("compaction" | "context_compaction") => &["encrypted_content"],
            Some("web_search_call") => &["status", "action"],
            Some("tool_search_call") => &["call_id", "status", "execution", "arguments"],
            Some("tool_search_output") => &["call_id", "status", "execution", "tools"],
            Some("apply_patch_call" | "computer_call" | "local_shell_call" | "shell_call") => &[
                "call_id",
                "status",
                "action",
                "actions",
                "operation",
                "pending_safety_checks",
                "environment",
            ],
            Some(
                "computer_call_output"
                | "apply_patch_call_output"
                | "local_shell_call_output"
                | "shell_call_output",
            ) => &[
                "call_id",
                "status",
                "output",
                "acknowledged_safety_checks",
                "max_output_length",
            ],
            Some("message") => &["role", "content", "phase"],
            Some("agent_message") => &["author", "recipient", "content"],
            Some("image_generation_call") => &["status", "revised_prompt", "result"],
            Some("function_call") => &["call_id", "namespace", "name", "arguments"],
            Some("custom_tool_call") => &["call_id", "namespace", "name", "input"],
            Some("function_call_output" | "custom_tool_call_output") => {
                &["call_id", "name", "namespace", "output"]
            }
            Some("reasoning") => &["summary", "content", "encrypted_content"],
            _ => return Err(serde::ser::Error::custom("unsupported transport input")),
        };
        map.serialize_entry("type", &item["type"])?;
        if self.1 && carries_cipher(item) {
            if let Some(cipher) = item["encrypted_content"].as_str() {
                map.serialize_entry("encrypted_content", cipher)?;
            }
            if item["type"] == "function_call"
                && let Some(args) = item["encrypted_function_args"].as_array()
            {
                map.serialize_entry("encrypted_function_args", args)?;
            }
        }
        for &key in fields {
            let Some(value) = item.get(key) else { continue };
            if key == "phase" && !matches!(value.as_str(), Some("commentary" | "final_answer")) {
                continue;
            }
            if matches!(
                key,
                "action"
                    | "actions"
                    | "operation"
                    | "pending_safety_checks"
                    | "environment"
                    | "acknowledged_safety_checks"
                    | "max_output_length"
                    | "tools"
            ) || (key == "output"
                && !matches!(
                    item["type"].as_str(),
                    Some("function_call_output" | "custom_tool_call_output")
                ))
            {
                map.serialize_entry(key, &Envelope::nested(value))?;
            } else if key == "arguments" && item["type"] == "tool_search_call" {
                map.serialize_entry(key, value)?;
            } else if let Some(text) = value.as_str() {
                map.serialize_entry(key, text)?;
            } else if matches!(key, "content" | "summary" | "output")
                && let Some(parts) = value.as_array()
            {
                map.serialize_entry(key, &Parts(parts))?;
            }
        }
        map.end()
    }
}

struct Parts<'a>(&'a [Value]);
impl Serialize for Parts<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(Part))
    }
}

struct Part<'a>(&'a Value);
impl Serialize for Part<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let part = self.0;
        let mut map = serializer.serialize_map(None)?;
        let kind = part["type"].as_str().unwrap_or_default();
        if kind == "input_video_reference" {
            map.serialize_entry("type", "input_text")?;
            map.serialize_entry("text", &part.to_string())?;
            return map.end();
        }
        map.serialize_entry("type", kind)?;
        let fields: &[&str] = match kind {
            "input_image" => &["image_url", "detail"],
            "input_audio" => &["audio_url"],
            "encrypted_content" => &["encrypted_content"],
            _ => &["text"],
        };
        for &field in fields {
            if let Some(value) = part[field].as_str() {
                map.serialize_entry(field, value)?;
            }
        }
        map.end()
    }
}

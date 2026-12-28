//! Share the pinned SDK's wire layout after route-specific projection. Never
//! feed a raw client payload or use this representation to authorize reuse.
use codex_api::{Reasoning, ReasoningContext, ResponsesApiRequest, create_text_param_for_request};
use codex_protocol::models::ResponseItem;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize, Serializer, ser::SerializeMap};
use serde_json::{Value, value::RawValue};

enum Transport<'a> {
    Http,
    WebSocket(Option<&'a str>),
}

pub(super) struct Body<'a, T> {
    options: &'a Value,
    input: T,
    transport: Transport<'a>,
}

impl<'a, T> Body<'a, T> {
    pub(super) fn http(options: &'a Value, input: T) -> Self {
        Self {
            options,
            input,
            transport: Transport::Http,
        }
    }
    pub(super) fn websocket(options: &'a Value, input: T, previous: Option<&'a str>) -> Self {
        Self {
            options,
            input,
            transport: Transport::WebSocket(previous),
        }
    }
}

pub(super) fn reasoning_controls(reasoning: &Value) -> Option<Reasoning> {
    reasoning.is_object().then(|| Reasoning {
        effort: Deserialize::deserialize(&reasoning["effort"]).ok(),
        summary: Deserialize::deserialize(&reasoning["summary"]).ok(),
        context: match reasoning["context"].as_str() {
            Some("all_turns") => Some(ReasoningContext::AllTurns),
            Some("current_turn") => Some(ReasoningContext::CurrentTurn),
            Some("auto") => Some(ReasoningContext::Auto),
            _ => None,
        },
    })
}

// The core builder is private. Use the already authorized relay options, never
// the original request. Skip fields absent on the caller's projection below.
fn envelope(options: &Value) -> ResponsesApiRequest {
    let reasoning = &options["reasoning"];
    let text = &options["text"];
    ResponsesApiRequest {
        model: options["model"].as_str().unwrap_or_default().to_owned(),
        stream: true,
        service_tier: options["service_tier"].as_str().map(str::to_owned),
        // Stream one item at a time. A second full history can include large
        // media, and some items contain extensions absent from ResponseItem.
        input: vec![],
        tools: options.get("tools").and_then(|tools| {
            let raw = serde_json::value::to_raw_value(&Ordered(tools, Shape::Tool)).ok()?;
            Some(codex_api::ResponsesApiTools::from(
                std::sync::Arc::<RawValue>::from(raw),
            ))
        }),
        tool_choice: options["tool_choice"].as_str().unwrap_or("auto").to_owned(),
        parallel_tool_calls: options["parallel_tool_calls"].as_bool().unwrap_or(false),
        reasoning: reasoning_controls(reasoning),
        store: false,
        stream_options: None,
        include: Deserialize::deserialize(&options["include"]).unwrap_or_default(),
        prompt_cache_key: options["prompt_cache_key"].as_str().map(str::to_owned),
        prompt_cache_options: None,
        text: create_text_param_for_request(
            Deserialize::deserialize(&text["verbosity"]).ok(),
            &text["format"].get("schema").cloned(),
            text["format"]["strict"].as_bool().unwrap_or(false),
        ),
        client_metadata: Deserialize::deserialize(&options["client_metadata"]).ok(),
        access_programs: None,
        request_country: Default::default(),
    }
}

impl<T: Serialize> Serialize for Body<'_, T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::Error;
        let options = self
            .options
            .as_object()
            .ok_or_else(|| S::Error::custom("invalid Responses options"))?;
        // Keep the SDK's field order even when serde_json::Value uses BTreeMap.
        // Only options are buffered here. Never append an option that
        // payload()/transport::prepare did not allow or synthesize.
        let http = envelope(self.options);
        let bytes = match self.transport {
            Transport::Http => serde_json::to_vec(&http),
            Transport::WebSocket(previous) => {
                let mut frame = codex_api::ResponseCreateWsRequest::from(&http);
                frame.previous_response_id = previous.map(str::to_owned);
                serde_json::to_vec(&codex_api::ResponsesWsRequest::ResponseCreate(frame))
            }
        }
        .map_err(S::Error::custom)?;
        let fields: IndexMap<&str, &RawValue> =
            serde_json::from_slice(&bytes).map_err(S::Error::custom)?;
        let mut map = serializer.serialize_map(None)?;
        for (&key, raw) in &fields {
            if key == "input" {
                map.serialize_entry(key, &self.input)?;
            } else if matches!(key, "type" | "previous_response_id") {
                // These fields only come from the chosen upstream transport and its verified cursor.
                map.serialize_entry(key, raw)?;
            } else if let Some(value) = options.get(key) {
                // Deserialization can coerce custom efforts or omit extensions.
                // Preserve the complete source value on any such difference.
                // The raw tool catalog was encoded directly from this value.
                // Keep local metadata deterministic instead of reordering a HashMap.
                if key == "tools"
                    || (key != "client_metadata"
                        && serde_json::from_str::<Value>(raw.get()).is_ok_and(|v| &v == value))
                {
                    map.serialize_entry(key, raw)?;
                } else {
                    map.serialize_entry(key, value)?;
                }
            }
        }
        for (key, value) in options {
            if !matches!(key.as_str(), "input" | "type" | "previous_response_id")
                && !fields.contains_key(key.as_str())
            {
                map.serialize_entry(key, value)?;
            }
        }
        map.end()
    }
}

// SDK media types own their strings. Stream base64 directly from the existing
// validated storage instead of making extra copies to compare representations.
pub(super) fn has_media(item: &Value) -> bool {
    let items = std::slice::from_ref(item);
    crate::media::history_has(items, "input_image")
        || crate::media::history_has(items, "input_audio")
}

pub(super) struct WireItem<'a>(pub(super) &'a Value);
impl Serialize for WireItem<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // AdditionalTools stores untyped Values. Preserve the original tool and
        // schema ordering even though the relay uses sorted JSON maps.
        if self.0["type"] != "additional_tools"
            && !has_media(self.0)
            && let Ok(item) = ResponseItem::deserialize(self.0)
            && serde_json::to_value(&item).is_ok_and(|v| &v == self.0)
        {
            return item.serialize(serializer);
        }
        // Host-only tool records, unknown provider extensions and explicit nulls
        // may disappear on a typed round trip. Keep these items lossless.
        Ordered(self.0, Shape::Item).serialize(serializer)
    }
}

#[derive(Clone, Copy)]
enum Shape {
    Item,
    Tool,
    Schema,
    Properties,
    Part,
    Metadata,
    Attribution,
    Source,
}
struct Ordered<'a>(&'a Value, Shape);
impl Serialize for Ordered<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use Shape::*;
        let Self(value, shape) = *self;
        if let Some(items) = value.as_array() {
            return serializer.collect_seq(items.iter().map(|v| Ordered(v, shape)));
        }
        let Some(object) = value.as_object() else {
            return value.serialize(serializer);
        };
        let fields: &[&str] = match shape {
            Item => match value["type"].as_str() {
                Some("additional_tools") => &["type", "id", "role", "tools"],
                Some("message") => &[
                    "type",
                    "encrypted_content",
                    "status",
                    "id",
                    "role",
                    "content",
                    "phase",
                ],
                Some("agent_message") => &["type", "id", "author", "recipient", "content"],
                Some("reasoning") => &["type", "id", "summary", "content", "encrypted_content"],
                Some("function_call") => &[
                    "type",
                    "encrypted_content",
                    "status",
                    "id",
                    "name",
                    "namespace",
                    "arguments",
                    "encrypted_function_args",
                    "call_id",
                ],
                Some("function_call_output") => {
                    &["type", "id", "call_id", "name", "namespace", "output"]
                }
                Some("compaction" | "context_compaction") => &["type", "id", "encrypted_content"],
                _ => &["type"],
            },
            Tool => &[
                "type",
                "name",
                "description",
                "strict",
                "parameters",
                "output_schema",
                "tools",
            ],
            Schema => &[
                "$ref",
                "type",
                "description",
                "encrypted",
                "enum",
                "items",
                "minItems",
                "properties",
                "required",
                "additionalProperties",
                "anyOf",
                "oneOf",
                "allOf",
                "$defs",
                "definitions",
            ],
            Part => &[
                "type",
                "text",
                "image_url",
                "audio_url",
                "file_id",
                "detail",
                "annotations",
                "logprobs",
            ],
            Metadata => &[
                "turn_id",
                "create_time",
                "content_item_kinds",
                "content_item_metadata",
                "cell_id",
                "executed_tool_calls",
            ],
            Attribution => &["provenance"],
            Source => &["type"],
            // User property names, even "type" or "items", stay sorted by name.
            Properties => {
                return serializer.collect_map(object.iter().map(|(k, v)| (k, Ordered(v, Schema))));
            }
        };
        let mut map = serializer.serialize_map(Some(object.len()))?;
        let ordered = fields.iter().filter_map(|key| object.get_key_value(*key));
        for (key, child) in
            ordered.chain(object.iter().filter(|(k, _)| !fields.contains(&k.as_str())))
        {
            let next = match (shape, key.as_str()) {
                (Item | Tool, "tools") => Tool,
                (Tool, "parameters" | "output_schema")
                | (Schema, "items" | "additionalProperties" | "anyOf" | "oneOf" | "allOf") => {
                    Schema
                }
                (Schema, "properties" | "$defs" | "definitions") => Properties,
                (Item, "content" | "summary" | "output") => Part,
                (Item, "internal_chat_message_metadata_passthrough") => Metadata,
                (Metadata, "content_item_metadata") => Attribution,
                (Attribution, "provenance") => Source,
                _ => {
                    map.serialize_entry(key, child)?;
                    continue;
                }
            };
            map.serialize_entry(key, &Ordered(child, next))?;
        }
        map.end()
    }
}

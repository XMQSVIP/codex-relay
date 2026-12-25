//! The local transcript is also used for authorization and continuation matching.
//! Project it only at serialization, without modifying its items or cursor offsets.
use serde::{Serialize, Serializer, ser::SerializeMap};
use serde_json::Value;

fn client_tool(tool: &Value) -> bool {
    matches!(tool["type"].as_str(), Some("function" | "custom")) && tool["execution"] != "server"
}

pub(super) fn client_catalog(tools: &[Value]) -> bool {
    tools.iter().all(|tool| {
        client_tool(tool)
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

pub(super) fn supported(item: &Value) -> bool {
    if item["execution"] == "server" {
        return false;
    }
    match item["type"].as_str() {
        Some("configuration_update") => item["reasoning"]["effort"]
            .as_str()
            .is_some_and(crate::responses::standard_effort),
        Some("additional_tools") => {
            item["role"] == "developer"
                && item["tools"].as_array().is_some_and(|v| client_catalog(v))
        }
        Some("message") => item["content"].as_array().is_some_and(|parts| {
            parts.iter().all(|part| {
                matches!(part["type"].as_str(), Some("input_text" | "output_text"))
                    && part["text"].is_string()
            })
        }),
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
                        )
                    })
                })
        }
        _ => false,
    }
}

// Only a selector, never arbitrary fields attached to a named choice.
pub(super) fn choice(choice: &Value) -> Value {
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

pub(super) struct Input<'a>(pub(super) &'a [Value]);
impl Serialize for Input<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // with_history resolves the effective tool catalog and reasoning effort.
        // Keep controls in the local transcript, never submit stale values twice.
        serializer.collect_seq(self.0.iter().filter(|i| !control(i)).map(Item))
    }
}

struct Item<'a>(&'a Value);
impl Serialize for Item<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let item = self.0;
        let mut map = serializer.serialize_map(None)?;
        // Keep call_id for tool correlation, not client-generated item IDs, agent
        // provenance, annotations, or opaque chat-message metadata passthrough.
        let fields: &[&str] = match item["type"].as_str() {
            Some("message") => &["role", "content", "phase"],
            Some("function_call") => &["call_id", "namespace", "name", "arguments"],
            Some("custom_tool_call") => &["call_id", "namespace", "name", "input"],
            Some("function_call_output" | "custom_tool_call_output") => {
                &["call_id", "namespace", "name", "output"]
            }
            Some("reasoning") => &["summary", "content", "encrypted_content"],
            _ => return Err(serde::ser::Error::custom("unsupported transport input")),
        };
        map.serialize_entry("type", &item["type"])?;
        for &key in fields {
            let Some(value) = item.get(key) else { continue };
            if key == "phase" && !matches!(value.as_str(), Some("commentary" | "final_answer")) {
                continue;
            }
            if let Some(text) = value.as_str() {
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
        #[derive(Serialize)]
        struct Part<'a> {
            r#type: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            text: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            encrypted_content: Option<&'a str>,
        }
        serializer.collect_seq(self.0.iter().map(|part| {
            let kind = part["type"].as_str().unwrap_or_default();
            if kind == "encrypted_content" {
                Part {
                    r#type: kind,
                    text: None,
                    encrypted_content: part["encrypted_content"].as_str(),
                }
            } else {
                Part {
                    r#type: kind,
                    text: part["text"].as_str(),
                    encrypted_content: None,
                }
            }
        }))
    }
}

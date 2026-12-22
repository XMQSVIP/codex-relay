#[cfg(test)]
use super::resolve;
use super::{
    NATIVE_NAMESPACE_DESCRIPTION_CHARS, SEARCH_NAME, identities, member_name, native_declarations,
    native_name, original_identity,
};
use crate::responses::{client_actions, events, video};
use serde_json::{Value, json};
use std::borrow::Cow;

/// Initial registration has a bounded description, but the model must see the
/// complete caller contract. Only supplement namespaces absent from the full
/// history; embedded declarations must retain their original position/version.
/// Use the resolved catalog, not superseded top-level declarations, so this
/// context is covered by the same complete settings digest as thread reuse.
fn namespace_description_items(tools: &[Value], history: &[Value]) -> Vec<Value> {
    let declared: std::collections::HashSet<&str> = history
        .iter()
        .filter(|item| {
            matches!(
                item["type"].as_str(),
                Some("additional_tools" | "tool_search_output")
            )
        })
        .filter_map(|item| item["tools"].as_array())
        .flatten()
        .filter(|tool| tool["type"] == "namespace")
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    tools
        .iter()
        .filter(|tool| {
            tool["type"] == "namespace"
                && !declared.contains(tool["name"].as_str().unwrap())
                && tool["description"].as_str().is_some_and(|description| {
                    description
                        .chars()
                        .nth(NATIVE_NAMESPACE_DESCRIPTION_CHARS)
                        .is_some()
                })
        })
        // Keep separate declarations independently batchable.
        .map(|tool| {
            json!({"type":"additional_tools","role":"developer",
            "tools":native_declarations(std::slice::from_ref(tool))})
        })
        .collect()
}

/// Shared by execution and resource accounting. Supplements belong to the new
/// native thread only, never to the client's append-only history ledger.
pub(in crate::responses) fn native_input<'a>(
    history: &'a [Value],
    disabled: bool,
    tools: &[Value],
    offset: Option<usize>,
) -> Vec<Cow<'a, Value>> {
    let mut items = if offset.is_none() && !disabled {
        namespace_description_items(tools, history)
            .into_iter()
            .map(Cow::Owned)
            .collect()
    } else {
        vec![]
    };
    items.extend(project(&history[offset.unwrap_or(0)..], disabled, tools));
    items
}

#[cfg(test)]
pub(in crate::responses) fn native_history(history: &[Value], disabled: bool) -> Vec<Value> {
    native_history_with_catalog(
        history,
        disabled,
        &resolve(&[], history).unwrap_or_default(),
    )
}
#[cfg(test)]
pub(in crate::responses) fn native_history_with_catalog(
    history: &[Value],
    disabled: bool,
    tools: &[Value],
) -> Vec<Value> {
    project(history, disabled, tools)
        .into_iter()
        .map(Cow::into_owned)
        .collect()
}

fn project<'a>(history: &'a [Value], disabled: bool, tools: &[Value]) -> Vec<Cow<'a, Value>> {
    project_with_map(history.iter(), disabled, &identities(tools))
}

pub(super) fn project_with_map<'a>(
    history: impl Iterator<Item = &'a Value>,
    disabled: bool,
    map: &[super::Identity],
) -> Vec<Cow<'a, Value>> {
    let mut calls = std::collections::HashMap::new();
    history
        .flat_map(|item| {
            if item["type"] == "message" {
                return [
                    Some(video::project_message(item).map_or(Cow::Borrowed(item), Cow::Owned)),
                    None,
                ];
            }
            if matches!(
                item["type"].as_str(),
                Some(
                    "reasoning"
                        | "image_generation_call"
                        | "web_search_call"
                        | "compaction"
                        | "context_compaction"
                        | "configuration_update"
                        | "agent_message"
                )
            ) || (item["type"] == "local_shell_call" && item["call_id"].is_null())
                || (item["type"] == "function_call_output"
                    && !item["name"].is_string()
                    && !item["namespace"].is_string())
            {
                return [Some(Cow::Borrowed(item)), None];
            }
            let original_type = item["type"].clone();
            let mut item = if let Some(mut call) = client_actions::function_call(item) {
                events::opaque_fields(item, &mut call);
                call
            } else if client_actions::is_result(item) {
                let mut result = client_actions::function_result(item);
                events::opaque_fields(item, &mut result);
                result
            } else {
                item.clone()
            };
            let original_call = matches!(
                item["type"].as_str(),
                Some("function_call" | "custom_tool_call")
            );
            let identity = if original_call {
                let found = original_identity(
                    map,
                    item["namespace"].as_str(),
                    item["name"].as_str().unwrap_or(""),
                )
                .cloned();
                if let (Some(id), Some(entry)) = (item["call_id"].as_str(), found.clone()) {
                    calls.insert(id.to_owned(), entry);
                }
                found
            } else {
                item["call_id"]
                    .as_str()
                    .and_then(|id| calls.get(id))
                    .cloned()
            };
            let mut loaded = None;
            match item["type"].as_str() {
                Some("compaction_trigger") => return [None, None],
                Some("tool_search_call") if item["execution"] == "client" => {
                    item["type"] = json!("function_call");
                    item["name"] = json!(SEARCH_NAME);
                    item["arguments"] = json!(item["arguments"].to_string());
                    item.as_object_mut().unwrap().remove("execution");
                }
                Some("tool_search_output") if item["execution"] == "client" => {
                    let original = item.as_object_mut().unwrap().remove("tools").unwrap();
                    let tools = json!(if disabled {
                        vec![]
                    } else {
                        native_declarations(original.as_array().unwrap())
                    });
                    loaded =
                        Some(json!({"type":"additional_tools","role":"developer","tools":tools}));
                    item["type"] = json!("function_call_output");
                    item["output"] = json!(tools.to_string());
                    item.as_object_mut().unwrap().remove("execution");
                }
                Some("additional_tools" | "tool_search_output") => {
                    item["tools"] = if disabled {
                        json!([])
                    } else {
                        json!(native_declarations(item["tools"].as_array().unwrap()))
                    };
                }
                Some("custom_tool_call") => {
                    item["type"] = json!("function_call");
                    item["arguments"] = json!(json!({"input":item["input"]}).to_string());
                    item.as_object_mut().unwrap().remove("input");
                }
                Some("custom_tool_call_output") => item["type"] = json!("function_call_output"),
                _ => {}
            }
            if item["type"] != original_type {
                // Item IDs are typed (ctc/ctco, etc.). They cannot be replayed
                // as function IDs. These IDs are optional in injected history;
                // call_id, which pairs calls/results/notifications, stays intact.
                item.as_object_mut().unwrap().remove("id");
            }
            if item["type"] == "function_call"
                || (item["type"] == "function_call_output"
                    && (item["name"].is_string() || item["namespace"].is_string()))
            {
                if let Some(entry) = identity {
                    // A nameless final result must remain nameless: code-mode
                    // uses the presence of name to distinguish notify updates.
                    if item["type"] == "function_call" || item["name"].is_string() {
                        item["name"] = json!(entry.native_name);
                    }
                    if let Some(ns) = entry.native_namespace {
                        item["namespace"] = json!(ns);
                    } else {
                        item.as_object_mut().unwrap().remove("namespace");
                    }
                } else {
                    if let Some(ns) = item["namespace"].as_str() {
                        item["namespace"] = json!(native_name(ns, true));
                    }
                    if let Some(name) = item["name"].as_str() {
                        item["name"] = json!(member_name(name, item["namespace"].is_null()));
                    }
                }
            }
            [Some(Cow::Owned(item)), loaded.map(Cow::Owned)]
        })
        .flatten()
        .collect()
}

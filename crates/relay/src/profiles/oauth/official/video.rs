//! A client-held video is a dynamic function, never a hosted file or a server path.
use super::{Request, Result, Value, invalid};
use crate::responses::video;
use serde_json::json;
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
};

pub(super) const NAME: &str = "video_read";

fn declares(tools: &[Value]) -> bool {
    tools.iter().any(|t| t["type"] == NAME)
}
fn collision(tools: &[Value]) -> bool {
    tools
        .iter()
        .any(|t| t["name"] == NAME || t["tools"].as_array().is_some_and(|ts| collision(ts)))
}

pub(super) fn compatible(request: &Request, history: &[Value]) -> bool {
    let catalogs = || {
        history
            .iter()
            .filter(|v| v["type"] == "additional_tools")
            .filter_map(|v| v["tools"].as_array())
    };
    if !declares(&request.tools) && !catalogs().any(|ts| declares(ts)) {
        return true;
    }
    !collision(&request.tools)
        && !catalogs().any(|ts| collision(ts))
        && !history.iter().any(|i| i["name"] == NAME)
}

pub(super) fn tools(request: &Request) -> Cow<'_, [Value]> {
    if request.tool_choice == "none" {
        return Cow::Borrowed(&[]);
    }
    if !declares(&request.tools) {
        return Cow::Borrowed(&request.tools);
    }
    Cow::Owned(
        request
            .tools
            .iter()
            .map(|t| {
                if t["type"] == NAME {
                    video::function(NAME)
                } else {
                    t.clone()
                }
            })
            .collect(),
    )
}

#[derive(Default)]
pub(super) struct Calls {
    next_sequence: u64,
    ids: HashSet<String>,
    indices: HashSet<u64>,
    completed: HashMap<String, Value>,
}

fn is_video(item: &Value) -> bool {
    item["type"] == "function_call"
        && item["name"] == NAME
        && (item["namespace"].is_null() || item["namespace"] == "functions")
}

impl Calls {
    pub(super) fn for_request(request: &Request) -> Option<Self> {
        (request.tool_choice != "none" && declares(&request.tools)).then(Self::default)
    }

    // As in the native adapter, wait for valid, complete arguments before emitting
    // the public pair. Re-number after filtering private function deltas.
    pub(super) fn sequence(&mut self, event: &mut Value) -> Option<Value> {
        let mut added = None;
        if event["type"] == "response.output_item.done"
            && matches!(
                event["item"]["type"].as_str(),
                Some("video_metadata_call" | "video_read_call")
            )
        {
            let mut start = event.clone();
            start["type"] = json!("response.output_item.added");
            if start["item"].get("status").is_some() {
                start["item"]["status"] = json!("in_progress");
            }
            start["sequence_number"] = self.next_sequence.into();
            self.next_sequence += 1;
            added = Some(start);
        }
        event["sequence_number"] = self.next_sequence.into();
        self.next_sequence += 1;
        added
    }

    fn convert(&mut self, request: &Request, item: &mut Value) -> Result<()> {
        if !is_video(item) {
            return Ok(());
        }
        if item["status"] == "incomplete" {
            return Err(invalid());
        }
        let id = item["call_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(invalid)?;
        let args = serde_json::from_str(item["arguments"].as_str().ok_or_else(invalid)?)
            .map_err(|_| invalid())?;
        // A terminal snapshot and the preceding item.done must agree, including the generated ID.
        if let Some(old) = self.completed.get(id) {
            if video::arguments(old) != args {
                return Err(invalid());
            }
            *item = old.clone();
        } else {
            let call = video::call(request, id, args)?;
            self.completed.insert(id.to_owned(), call.clone());
            *item = call;
        }
        Ok(())
    }

    pub(super) fn project(&mut self, request: &Request, event: &mut Value) -> Result<bool> {
        let terminal = matches!(
            event["type"].as_str(),
            Some("response.completed" | "response.incomplete")
        );
        if let Some(response) = event.get_mut("response").and_then(Value::as_object_mut) {
            if let Some(tools) = response.get_mut("tools").and_then(Value::as_array_mut) {
                for tool in tools {
                    if tool["type"] == "function" && tool["name"] == NAME {
                        *tool = json!({"type":NAME, "execution":"client"});
                    }
                }
            }
            if let Some(choice) = response.get_mut("tool_choice")
                && choice["name"] == NAME
            {
                *choice = request.tool_choice.clone();
            }
            if let Some(items) = response.get_mut("output").and_then(Value::as_array_mut) {
                if terminal {
                    for item in items {
                        self.convert(request, item)?;
                    }
                } else {
                    items.retain(|item| !is_video(item));
                }
            }
        }
        // Do not deliver partial video arguments as callable client functions.
        match event["type"].as_str() {
            Some("response.output_item.added") if is_video(&event["item"]) => {
                if let Some(id) = event["item"]["id"].as_str() {
                    self.ids.insert(id.to_owned());
                }
                if let Some(index) = event["output_index"].as_u64() {
                    self.indices.insert(index);
                }
                return Ok(false);
            }
            Some(
                "response.function_call_arguments.delta" | "response.function_call_arguments.done",
            ) => {
                return Ok(!(event["item_id"]
                    .as_str()
                    .is_some_and(|id| self.ids.contains(id))
                    || event["output_index"]
                        .as_u64()
                        .is_some_and(|i| self.indices.contains(&i))
                    || event["name"] == NAME));
            }
            Some("response.output_item.done") => self.convert(request, &mut event["item"])?,
            _ => (),
        }
        Ok(true)
    }
}

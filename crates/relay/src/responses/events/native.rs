//! app-server executes these functions itself. Only emit a completed hosted
//! item once both the execution event and the internal function output arrive.
use super::{Output, Request, calls, images, protocol, search};
use crate::error::{Error, Result};
use crate::responses::tool_arguments;
use serde_json::{Value, json};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Tool {
    Search,
    Image,
}

impl Tool {
    pub(super) fn requested(raw: &Value, request: &Request) -> Option<Self> {
        let (tool, required) = match (raw["namespace"].as_str()?, raw["name"].as_str()?) {
            ("web", "run") => (Self::Search, "web_search"),
            ("image_gen", "imagegen") => (Self::Image, "image_generation"),
            _ => return None,
        };
        (request.tool_choice != "none" && request.tools.iter().any(|t| t["type"] == required))
            .then_some(tool)
    }
}

pub(super) struct Call {
    tool: Tool,
    index: usize,
    completed: bool,
    output_received: bool,
}

impl Call {
    fn pending(&self) -> bool {
        !self.completed || !self.output_received
    }
}

impl Output {
    pub fn has_pending_native_tools(&self) -> bool {
        self.native_calls.values().any(Call::pending)
    }

    pub(super) fn native_started(
        &mut self,
        tool: Tool,
        raw: &Value,
        r: &Request,
        out: &mut Vec<Value>,
    ) -> Result<()> {
        let name = match tool {
            Tool::Search => "web.run",
            Tool::Image => "image_gen.imagegen",
        };
        let rejected = |reason| calls::reject_arguments(r, raw, name, reason);
        let arguments = raw["arguments"]
            .as_str()
            .ok_or_else(|| rejected("arguments 缺失或不是字符串"))?;
        if !tool_arguments::parse(arguments)
            .map_err(|error| rejected(error.reason()))?
            .is_object()
        {
            return Err(rejected("arguments 必须是 JSON 对象"));
        }
        let call = self.call_id(raw)?.to_owned();
        let index = self.items.len();
        // The hosted item has its own ID, distinct from the function call.
        let id = uuid::Uuid::new_v4().simple();
        let item = match tool {
            Tool::Search => {
                json!({"type":"web_search_call","id":format!("ws_{id}"),"status":"in_progress"})
            }
            Tool::Image => {
                json!({"type":"image_generation_call","id":format!("ig_{id}"),"status":"in_progress","result":null})
            }
        };
        self.items.push(item.clone());
        self.native_calls.insert(
            call,
            Call {
                tool,
                index,
                completed: false,
                output_received: false,
            },
        );
        self.bytes += arguments.len();
        self.record_output();
        out.push(
            self.event(
                json!({"type":"response.output_item.added","output_index":index,"item":item}),
            ),
        );
        Ok(())
    }

    pub(super) fn native_completed(
        &mut self,
        tool: Tool,
        native: &Value,
        out: &mut Vec<Value>,
    ) -> Result<()> {
        let id = native["id"].as_str().ok_or_else(protocol)?;
        let Some(call) = self.native_calls.get_mut(id).filter(|c| c.tool == tool) else {
            // Ordinary hosted calls also emit UI notifications but have their own raw item.
            return Ok(());
        };
        if call.completed {
            return Err(protocol());
        }
        let item = &mut self.items[call.index];
        self.bytes += match tool {
            Tool::Search => search::apply_result(native, item)?,
            Tool::Image => images::apply_result(native, item)?,
        };
        call.completed = true;
        self.finish_native(id, out)
    }

    pub(super) fn native_output(&mut self, raw: &Value, out: &mut Vec<Value>) -> Result<()> {
        let id = raw["call_id"].as_str().ok_or_else(protocol)?;
        let call = self.native_calls.get_mut(id).ok_or_else(protocol)?;
        if call.output_received || !(raw["output"].is_string() || raw["output"].is_array()) {
            return Err(protocol());
        }
        if call.tool == Tool::Search && crate::search::native_output_failed(raw) {
            return Err(Error::new(
                "UPSTREAM_TOOL_FAILED",
                "原生网页搜索执行失败，未重发请求。",
            ));
        }
        call.output_received = true;
        // Account for internal output without exposing it as a client callback.
        self.bytes += crate::media::json_size(&raw["output"])?;
        self.finish_native(id, out)
    }

    fn finish_native(&mut self, id: &str, out: &mut Vec<Value>) -> Result<()> {
        let call = &self.native_calls[id];
        if call.pending() {
            return Ok(());
        }
        let index = call.index;
        self.items[index]["status"] = json!("completed");
        let item = &self.items[index];
        self.finished
            .insert(item["id"].as_str().ok_or_else(protocol)?.to_owned());
        out.push(
            self.event(
                json!({"type":"response.output_item.done","output_index":index,"item":item}),
            ),
        );
        self.record_output();
        Ok(())
    }
}

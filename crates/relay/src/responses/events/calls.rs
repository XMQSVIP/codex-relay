use super::{Output, Request, opaque_fields, protocol};
use crate::{
    error::Result,
    responses::{client_actions, tool_catalog, tool_policy},
};
use serde_json::{Value, json};

impl Output {
    pub(super) fn client_call(
        &mut self,
        raw: &Value,
        kind: &str,
        id: String,
        r: &Request,
        out: &mut Vec<Value>,
    ) -> Result<()> {
        if r.tool_choice == "none" {
            return Err(tool_catalog::scope_error(
                "模型调用了本次请求已禁用的客户端工具。",
                raw["namespace"].as_str(),
                raw["name"].as_str().unwrap_or(""),
            ));
        }
        let native_name = raw["name"].as_str().ok_or_else(protocol)?;
        let native_custom = kind == "custom_tool_call";
        let original_namespace = raw["namespace"].as_str();
        let (namespace, name) = r
            .output_tool_identity(original_namespace, native_name)
            .ok_or_else(|| {
                tool_catalog::scope_error(
                    "模型调用了未注册的客户端函数。",
                    original_namespace,
                    native_name,
                )
            })?;
        let namespace = namespace.as_deref();
        let name = name.as_str();
        let custom = r.is_custom_tool(namespace, name);
        if native_custom && !custom {
            return Err(tool_catalog::scope_error(
                "模型返回的 custom 调用不属于已注册的客户端 custom 工具。",
                original_namespace,
                native_name,
            ));
        }
        let args = raw[if native_custom { "input" } else { "arguments" }]
            .as_str()
            .ok_or_else(protocol)?;
        let call = self.call_id(raw)?;
        tool_policy::check_arguments(r, namespace, name, args)?;
        if namespace.is_none()
            && let Some(action) = r
                .tools
                .iter()
                .filter_map(client_actions::definition)
                .find(|a| a.name == name)
        {
            let mut item = action.output(call, args, r)?;
            if raw["status"] == "incomplete" {
                return Err(protocol());
            }
            opaque_fields(raw, &mut item);
            let i = self.items.len();
            self.bytes += args.len();
            self.calls = true;
            let mut started = item.clone();
            if started.get("status").is_some() {
                started["status"] = json!("in_progress");
            }
            out.push(self.event(
                json!({"type":"response.output_item.added","output_index":i,"item":started}),
            ));
            out.push(
                self.event(
                    json!({"type":"response.output_item.done","output_index":i,"item":item}),
                ),
            );
            self.items.push(item);
            return Ok(());
        }
        if namespace.is_none()
            && name == tool_catalog::SEARCH_NAME
            && r.tools.iter().any(|t| t["type"] == "tool_search")
        {
            let arguments: Value = serde_json::from_str(args).map_err(|_| protocol())?;
            if !arguments.is_object() {
                return Err(protocol());
            }
            let i = self.items.len();
            // A translated tool-search call needs its own typed ID.
            let id = format!("tsc_{}", uuid::Uuid::new_v4().simple());
            let item = json!({"type":"tool_search_call","id":id,"call_id":call,"execution":"client","status":"completed","arguments":arguments});
            self.bytes += args.len();
            self.calls = true;
            out.push(
                self.event(
                    json!({"type":"response.output_item.added","output_index":i,"item":item}),
                ),
            );
            out.push(
                self.event(
                    json!({"type":"response.output_item.done","output_index":i,"item":item}),
                ),
            );
            self.items.push(item);
            return Ok(());
        }
        self.bytes += args.len();
        self.calls = true;
        let i = self.items.len();
        // The native protocol can also emit CustomToolCall directly,
        // even though dynamic registration uses a function envelope.
        // Freeform input must not be parsed as JSON or executed here.
        let payload = if native_custom {
            self.raw_custom_call = true;
            args.to_owned()
        } else if custom {
            let value: Value = serde_json::from_str(args).map_err(|_| protocol())?;
            value["input"].as_str().ok_or_else(protocol)?.to_owned()
        } else {
            args.to_owned()
        };
        let (kind, field, delta_event, done_event) = if custom {
            (
                "custom_tool_call",
                "input",
                "response.custom_tool_call_input.delta",
                "response.custom_tool_call_input.done",
            )
        } else {
            (
                "function_call",
                "arguments",
                "response.function_call_arguments.delta",
                "response.function_call_arguments.done",
            )
        };
        // Function and custom item IDs have different wire prefixes.
        // Keep call_id for callbacks, but give the translated item
        // one ctc_ ID shared by its added/delta/done events.
        let id = if custom && !native_custom {
            format!("ctc_{}", uuid::Uuid::new_v4().simple())
        } else {
            id
        };
        let mut item =
            json!({"type":kind,"id":id,"call_id":call,"name":name,"status":"in_progress"});
        item[field] = json!("");
        if let Some(namespace) = namespace {
            item["namespace"] = namespace.into();
        }
        out.push(
            self.event(json!({"type":"response.output_item.added","output_index":i,"item":item})),
        );
        out.push(
            self.event(json!({"type":delta_event,"item_id":id,"output_index":i,"delta":payload})),
        );
        let mut done = json!({"type":done_event,"item_id":id,"output_index":i,"name":name});
        done[field] = json!(payload);
        out.push(self.event(done));
        item[field] = payload.into();
        item["status"] = json!(if raw["status"] == "incomplete" {
            "incomplete"
        } else {
            "completed"
        });
        opaque_fields(raw, &mut item);
        out.push(
            self.event(json!({"type":"response.output_item.done","output_index":i,"item":item})),
        );
        self.items.push(item);
        Ok(())
    }
}

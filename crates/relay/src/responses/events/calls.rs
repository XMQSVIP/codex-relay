use super::{Output, Request, opaque_fields, protocol};
use crate::{
    error::{Error, Result},
    responses::{client_actions, request, tool_arguments, tool_catalog, tool_policy},
};
use serde_json::{Value, json};

// Never copy values or arbitrary keys from model output into the service log.
fn argument_shape(raw: &Value, native_custom: bool) -> Value {
    fn kind(value: &Value) -> &'static str {
        match value {
            Value::Null => "null",
            Value::Bool(_) => "boolean",
            Value::Number(_) => "number",
            Value::String(_) => "string",
            Value::Array(_) => "array",
            Value::Object(_) => "object",
        }
    }
    if native_custom {
        return json!({"input":raw.get("input").map(kind)});
    }
    let Some(args) = raw["arguments"].as_str() else {
        return json!({"arguments":raw.get("arguments").map(kind)});
    };
    let Ok(args) = serde_json::from_str::<Value>(args) else {
        return json!({"arguments":"invalid_json"});
    };
    let mut shape = json!({"arguments":kind(&args)});
    if let Some(fields) = args.as_object() {
        shape["fieldCount"] = json!(fields.len());
        for (key, value) in fields {
            if matches!(
                key.as_str(),
                "input"
                    | "code"
                    | "cmd"
                    | "command"
                    | "script"
                    | "source"
                    | "text"
                    | "yield_time_ms"
                    | "max_output_tokens"
            ) {
                shape[key] = json!(kind(value));
            } else if fields.len() == 1 || (fields.len() == 2 && fields.contains_key("input")) {
                shape["unknownFieldType"] = json!(kind(value));
            }
        }
    }
    shape
}

#[test]
fn argument_diagnostics_only_emit_known_field_types() {
    let raw = json!({"arguments":json!({"cmd":"PRIVATE","input":{"secret":"PRIVATE"},
        "PRIVATE":false,"code":null}).to_string()});
    assert_eq!(
        argument_shape(&raw, false),
        json!({"arguments":"object","fieldCount":4,
        "cmd":"string","input":"object","code":"null"})
    );
    assert_eq!(
        argument_shape(&json!({"arguments":r#"{"PRIVATE":"PRIVATE"}"#}), false),
        json!({"arguments":"object","fieldCount":1,"unknownFieldType":"string"})
    );
    assert_eq!(
        argument_shape(
            &json!({"arguments":r#"{"input":"PRIVATE","PRIVATE":false}"#}),
            false
        ),
        json!({"arguments":"object","fieldCount":2,"input":"string","unknownFieldType":"boolean"})
    );
    assert_eq!(
        argument_shape(
            &json!({"arguments":r#"{"input":"PRIVATE","yield_time_ms":123,"max_output_tokens":"PRIVATE"}"#}),
            false
        ),
        json!({"arguments":"object","fieldCount":3,"input":"string","yield_time_ms":"number","max_output_tokens":"string"})
    );
    assert_eq!(
        argument_shape(&json!({"arguments":"PRIVATE"}), false),
        json!({"arguments":"invalid_json"})
    );
    assert_eq!(
        argument_shape(&json!({"input":["PRIVATE"]}), true),
        json!({"input":"array"})
    );
}

// Invert the desktop parse_exec_source contract. Keep the full source intact,
// and never discard an unknown field or override an existing directive.
fn exec_with_options(parsed: &Value) -> Option<String> {
    const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;
    let fields = parsed.as_object()?;
    let source = fields.get("input")?.as_str()?;
    if !(2..=3).contains(&fields.len())
        || source.trim().is_empty()
        || source.trim_start().starts_with("// @exec:")
    {
        return None;
    }
    let mut options = json!({});
    for (key, value) in fields {
        match key.as_str() {
            "input" => continue,
            "yield_time_ms" | "max_output_tokens" if value.as_u64()? <= MAX_SAFE_INTEGER => {
                options[key] = value.clone();
            }
            _ => return None,
        }
    }
    Some(format!("// @exec: {options}\n{source}"))
}

// Only select malformed wrappers for feedback. Never strip extra fields or
// choose between input and code. The callback must match the whole object.
fn can_request_exec_correction(parsed: &Value) -> bool {
    let Some(fields) = parsed.as_object() else {
        return false;
    };
    if fields.contains_key("code") {
        return false;
    }
    match fields.get("input") {
        None => fields.len() == 1,
        Some(Value::String(_)) => fields.len() > 1,
        _ => false,
    }
}

// Only a registered desktop functions.exec may use an alternate text wrapper.
// Never turn arbitrary JSON, shell arguments, or incomplete JSON into source.
fn custom_input(
    value: Value,
    desktop_exec: bool,
) -> std::result::Result<(String, Option<&'static str>), &'static str> {
    match value {
        Value::String(input) if desktop_exec => Ok((input, Some("string"))),
        Value::Object(mut fields) => {
            if desktop_exec && fields.contains_key("code") {
                if fields.len() == 1
                    && let Some(Value::String(code)) = fields.remove("code")
                {
                    return Ok((code, Some("code")));
                }
                return Err("code 必须是唯一字段且为字符串");
            }
            match fields.remove("input") {
                Some(Value::String(input)) if fields.is_empty() => Ok((input, None)),
                Some(Value::String(_)) => Err("input 必须是唯一字段"),
                Some(_) => Err("input 必须是字符串"),
                None => Err("arguments 缺少 input 字段"),
            }
        }
        _ => Err("arguments 必须是包含 input 字符串的对象"),
    }
}

// Only use a resolved catalog identity or a fixed protocol name and reason.
// Raw arguments, unknown field names and parser errors can contain code.
pub(super) fn reject_arguments(
    r: &Request,
    raw: &Value,
    tool: &str,
    reason: &'static str,
) -> Error {
    if let Some(id) = r.request_id {
        crate::service_log::event!(
            "{}",
            json!({"event":"native_tool_arguments_rejected",
            "requestId":id,"tool":tool,"reason":reason,"shape":argument_shape(raw, raw["type"] == "custom_tool_call")})
        );
    }
    Error::new(
        "UPSTREAM_INVALID_RESPONSE",
        &format!("原生工具 {tool} 的 {reason}，未交付执行。"),
    )
}

impl Output {
    pub(super) fn search_item(&mut self, raw: &Value, kind: &str, r: &Request) -> Result<Value> {
        if r.tool_choice == "none" || !r.tools.iter().any(|t| t["type"] == "tool_search") {
            return Err(tool_catalog::scope_error(
                "原生返回了未注册的工具搜索调用。",
                None,
                kind,
            ));
        }
        // Native search items become history verbatim. Apply the same wire
        // constraints here, before a client sees an item it cannot replay.
        let item = request::normalize_input(Value::Array(vec![raw.clone()]))
            .map_err(|_| reject_arguments(r, raw, kind, "execution、call_id 或搜索内容无效"))?
            .pop()
            .ok_or_else(protocol)?;
        if kind == "tool_search_call" && raw["execution"] == "client" {
            self.client_call_id(raw)?;
        }
        Ok(item)
    }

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
        let rejected = |reason: &'static str| {
            let tool = namespace.map_or_else(|| name.to_owned(), |ns| format!("{ns}.{name}"));
            reject_arguments(r, raw, &tool, reason)
        };
        let args = if native_custom {
            raw["input"]
                .as_str()
                .ok_or_else(|| rejected("input 缺失或不是字符串"))?
        } else {
            raw["arguments"]
                .as_str()
                .ok_or_else(|| rejected("arguments 缺失或不是字符串"))?
        };
        let call = self.client_call_id(raw)?;
        // Non-strict functions keep their exact argument text. Only decode
        // arguments that the adapter itself must validate or translate.
        let parse = || tool_arguments::parse(args).map_err(|error| rejected(error.reason()));
        tool_policy::check_arguments(r, namespace, name, parse)?;
        let status = if raw["status"] == "incomplete" {
            "incomplete"
        } else {
            "completed"
        };
        if namespace.is_none()
            && let Some(action) = r
                .tools
                .iter()
                .filter_map(client_actions::definition)
                .find(|a| a.name == name)
        {
            if status == "incomplete" {
                return Err(rejected("status 为 incomplete，客户端操作不完整"));
            }
            let mut item = action.output(call, parse()?, r)?;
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
            let arguments = parse()?;
            if !arguments.is_object() {
                return Err(rejected("arguments 必须是 JSON 对象"));
            }
            let i = self.items.len();
            // A translated tool-search call needs its own typed ID.
            let id = format!("tsc_{}", uuid::Uuid::new_v4().simple());
            let mut item = json!({"type":"tool_search_call","id":id,"call_id":call,"execution":"client","status":status,"arguments":arguments});
            opaque_fields(raw, &mut item);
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
        // The native protocol can also emit CustomToolCall directly,
        // even though dynamic registration uses a function envelope.
        // Freeform input must not be parsed as JSON or executed here.
        let payload = if native_custom {
            self.custom_requires_history = true;
            args.to_owned()
        } else if custom {
            let desktop_exec = namespace == Some("functions") && name == "exec";
            let registered_exec = || {
                desktop_exec
                    && !self.incomplete
                    && raw["encrypted_function_args"].is_null()
                    && r.client_tool_identity(original_namespace, native_name)
                        .is_some_and(|(ns, tool)| ns.as_deref() == namespace && tool == name)
            };
            let parsed = match tool_arguments::parse(args) {
                Ok(parsed) => parsed,
                Err(error) => {
                    // The strict parser stops at the first duplicate. Require a
                    // complete object and mirror app-server's last-key-wins map
                    // solely to identify the callback that can receive a failure.
                    if matches!(error, tool_arguments::ParseError::Duplicate)
                        && !self.calls
                        && !self.has_pending_native_tools()
                        && raw["encrypted_content"].is_null()
                        && registered_exec()
                        && let Ok(Value::Object(fields)) = serde_json::from_str(args)
                    {
                        self.rejected_exec =
                            Some((call.to_owned(), crate::profiles::warm::digest(&fields)?));
                    }
                    return Err(rejected(error.reason()));
                }
            };
            let registered_exec = can_request_exec_correction(&parsed) && registered_exec();
            let (input, alternate) = if registered_exec
                && raw["encrypted_content"].is_null()
                && tool_catalog::accepts_exec_pragma(&r.tools)
                && let Some(source) = exec_with_options(&parsed)
            {
                (source, Some("pragma"))
            } else {
                if registered_exec && !self.calls && !self.has_pending_native_tools() {
                    self.rejected_exec =
                        Some((call.to_owned(), crate::profiles::warm::digest(&parsed)?));
                }
                custom_input(parsed, desktop_exec).map_err(rejected)?
            };
            if let Some(shape) = alternate {
                self.custom_requires_history = true;
                if let Some(id) = r.request_id {
                    crate::service_log::event!(
                        "{}",
                        json!({"event":"native_tool_arguments_normalized",
                        "requestId":id,"tool":"functions.exec","shape":shape})
                    );
                }
            }
            input
        } else {
            args.to_owned()
        };
        self.bytes += args.len();
        self.calls = true;
        let i = self.items.len();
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
        item["status"] = json!(status);
        opaque_fields(raw, &mut item);
        out.push(
            self.event(json!({"type":"response.output_item.done","output_index":i,"item":item})),
        );
        self.items.push(item);
        Ok(())
    }
}

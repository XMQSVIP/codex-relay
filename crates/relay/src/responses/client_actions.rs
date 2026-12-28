//! Responses client-executed actions. Only register dynamic callbacks. Never give
//! app-server a shell, patch handler, or access to a caller's desktop.
use super::{invalid, video};
use crate::error::{Error, Result};
use serde_json::{Value, json};

#[derive(Clone, Copy)]
pub(super) struct Action {
    kind: &'static str,
    pub name: &'static str,
    call: &'static str,
    prefix: &'static str,
    field: &'static str,
}
const ACTIONS: [Action; 6] = [
    Action {
        kind: "video_read",
        name: "__relay_client_video_read",
        call: "video_read_call",
        prefix: "vrc",
        field: "video_id",
    },
    Action {
        kind: "computer",
        name: "__relay_client_computer",
        call: "computer_call",
        prefix: "cu",
        field: "actions",
    },
    Action {
        kind: "computer_use_preview",
        name: "__relay_client_computer_preview",
        call: "computer_call",
        prefix: "cu",
        field: "action",
    },
    Action {
        kind: "shell",
        name: "__relay_client_shell",
        call: "shell_call",
        prefix: "sh",
        field: "action",
    },
    Action {
        kind: "local_shell",
        name: "__relay_client_local_shell",
        call: "local_shell_call",
        prefix: "lsh",
        field: "action",
    },
    Action {
        kind: "apply_patch",
        name: "__relay_client_apply_patch",
        call: "apply_patch_call",
        prefix: "apc",
        field: "operation",
    },
];
pub(super) fn definition(tool: &Value) -> Option<Action> {
    ACTIONS.into_iter().find(|a| tool["type"] == a.kind)
}
pub(super) fn from_call(item: &Value) -> Option<Action> {
    ACTIONS.into_iter().find(|a| {
        (item["type"] == a.call
            || (a.kind == "video_read" && item["type"] == "video_metadata_call"))
            && (a.call != "computer_call" || (a.field == "actions") == item["actions"].is_array())
    })
}
pub(super) fn is_result(v: &Value) -> bool {
    matches!(
        v["type"].as_str(),
        Some(
            "computer_call_output"
                | "video_metadata_call_output"
                | "video_read_call_output"
                | "shell_call_output"
                | "local_shell_call_output"
                | "apply_patch_call_output"
        )
    )
}
fn valid_checks(checks: &Value) -> bool {
    checks.is_null()
        || checks.as_array().is_some_and(|list| {
            let mut seen = std::collections::HashSet::new();
            list.iter().all(|v| {
                v["id"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty() && s.len() <= 256 && seen.insert(s))
            })
        })
}
fn screen_action(a: &Value) -> bool {
    let point = |p: &Value| p["x"].is_i64() && p["y"].is_i64();
    match a["type"].as_str() {
        Some("click") => {
            point(a)
                && matches!(
                    a["button"].as_str(),
                    Some("left" | "right" | "middle" | "back" | "forward" | "wheel")
                )
        }
        Some("double_click" | "move") => point(a),
        Some("scroll") => point(a) && a["scroll_x"].is_i64() && a["scroll_y"].is_i64(),
        Some("keypress") => strings(&a["keys"]),
        Some("type") => a["text"].is_string(),
        Some("drag") => a["path"]
            .as_array()
            .is_some_and(|v| !v.is_empty() && v.iter().all(point)),
        Some("screenshot" | "wait") => true,
        _ => false,
    }
}
fn strings(v: &Value) -> bool {
    v.as_array()
        .is_some_and(|list| !list.is_empty() && list.iter().all(Value::is_string))
}
impl Action {
    pub fn validate(self, t: &Value) -> Result<()> {
        if self.kind == "video_read" {
            return video::validate_tool(t);
        }
        if t.get("name").is_some() {
            return Err(invalid("专用客户端工具不能指定自定义名称。"));
        }
        if self.kind == "shell"
            && !t["environment"].is_null()
            && t["environment"]["type"] != "local"
        {
            return Err(invalid("托管 shell 需要支持容器的 API Key 直连账户。"));
        }
        if self.kind == "computer_use_preview"
            && !(t["display_width"].as_u64().is_some_and(|s| s > 0)
                && t["display_height"].as_u64().is_some_and(|s| s > 0)
                && t["environment"].is_string())
        {
            return Err(invalid("computer_use_preview 缺少有效显示尺寸或环境。"));
        }
        Ok(())
    }
    pub fn function(self, tool: &Value) -> Value {
        if self.kind == "video_read" {
            return video::function(self.name);
        }
        let point = json!({"type":"object","properties":{"x":{"type":"integer"},"y":{"type":"integer"}},"required":["x","y"]});
        let screen = json!({"type":"object","properties":{
            "type":{"enum":["click","double_click","drag","keypress","move","screenshot","scroll","type","wait"]},
            "button":{"enum":["left","right","middle","back","forward","wheel"]},
            "x":{"type":"integer"},"y":{"type":"integer"},"keys":{"type":"array","items":{"type":"string"}},
            "path":{"type":"array","items":point},"text":{"type":"string"},"scroll_x":{"type":"integer"},"scroll_y":{"type":"integer"}
        },"required":["type"]});
        let (desc, schema) = match self.kind {
            "computer" => (
                "Request ordered screen actions on the client's computer. Request a screenshot to observe the screen. Include any pending safety checks for user review.",
                json!({"type":"array","items":screen,"minItems":1}),
            ),
            "computer_use_preview" => (
                "Request a single action on the client's screen. Include any pending safety checks for user review.",
                screen,
            ),
            "shell" => (
                "Request commands in the caller's local shell.",
                json!({"type":"object","properties":{"commands":{"type":"array","items":{"type":"string"}},"timeout_ms":{"type":["integer","null"]},"max_output_length":{"type":["integer","null"]}},"required":["commands"]}),
            ),
            "local_shell" => (
                "Request execution of an argument vector on the client.",
                json!({"type":"object","properties":{"type":{"enum":["exec"]},"command":{"type":"array","items":{"type":"string"}},"env":{"type":"object","additionalProperties":{"type":"string"}},"timeout_ms":{"type":["integer","null"]},"user":{"type":["string","null"]},"working_directory":{"type":["string","null"]}},"required":["type","command"]}),
            ),
            _ => (
                "Request a file patch on the client. Include the V4A diff for create_file and update_file.",
                json!({"type":"object","properties":{"type":{"enum":["create_file","update_file","delete_file"]},"path":{"type":"string"},"diff":{"type":"string"}},"required":["type","path"]}),
            ),
        };
        let mut description = desc.to_owned();
        if self.kind == "computer_use_preview" {
            description.push_str(&format!(
                " Display {}x{}, environment {}.",
                tool["display_width"], tool["display_height"], tool["environment"]
            ));
        }
        let mut props = json!({(self.field):schema});
        if self.call == "computer_call" {
            props["pending_safety_checks"] = json!({"type":"array","items":{"type":"object","properties":{"id":{"type":"string"},"code":{"type":"string"},"message":{"type":"string"}},"required":["id"]}});
        }
        json!({"type":"function","name":self.name,"description":description,
          "parameters":{"type":"object","properties":props,"required":[self.field],"additionalProperties":false}})
    }
    pub fn valid(self, v: &Value) -> bool {
        let a = &v[self.field];
        match self.kind {
            "computer" => {
                v["action"].is_null()
                    && a.as_array()
                        .is_some_and(|acts| !acts.is_empty() && acts.iter().all(screen_action))
                    && valid_checks(&v["pending_safety_checks"])
            }
            "computer_use_preview" => {
                v["actions"].is_null()
                    && screen_action(a)
                    && valid_checks(&v["pending_safety_checks"])
            }
            "local_shell" => a["type"] == "exec" && strings(&a["command"]),
            "shell" => strings(&a["commands"]),
            _ => {
                a["path"].as_str().is_some_and(|s| !s.is_empty())
                    && match a["type"].as_str() {
                        Some("delete_file") => true,
                        Some("update_file" | "create_file") => a["diff"].is_string(),
                        _ => false,
                    }
            }
        }
    }
    pub fn output(self, call: &str, mut args: Value, request: &super::Request) -> Result<Value> {
        let err = || {
            Error::new(
                "UPSTREAM_INVALID_RESPONSE",
                "客户端操作参数无效，未交付执行。",
            )
        };
        if self.kind == "video_read" {
            return video::call(request, call, args);
        }
        if !self.valid(&args)
            || !args.as_object().is_some_and(|v| {
                v.keys().all(|k| {
                    k == self.field
                        || (self.call == "computer_call" && k == "pending_safety_checks")
                })
            })
        {
            return Err(err());
        }
        let id = format!("{}_{}", self.prefix, uuid::Uuid::new_v4().simple());
        let mut item = json!({"type":self.call,"id":id,"call_id":call,"status":"completed"});
        item[self.field] = args[self.field].take();
        if self.call == "computer_call" {
            item["pending_safety_checks"] = args
                .get_mut("pending_safety_checks")
                .map(Value::take)
                .filter(Value::is_array)
                .unwrap_or_else(|| json!([]));
        }
        if self.kind == "shell" {
            item["environment"] = json!({"type":"local"});
        }
        Ok(item)
    }
    pub fn arguments(self, item: &Value) -> Value {
        if self.kind == "video_read" {
            return video::arguments(item);
        }
        let mut args = json!({(self.field):item[self.field]});
        if self.call == "computer_call"
            && item["pending_safety_checks"]
                .as_array()
                .is_some_and(|v| !v.is_empty())
        {
            args["pending_safety_checks"] = item["pending_safety_checks"].clone();
        }
        args
    }
    pub fn digest(self, args: &Value) -> Result<[u8; 32]> {
        let mut args = args.clone();
        if self.call == "computer_call"
            && args["pending_safety_checks"]
                .as_array()
                .is_some_and(Vec::is_empty)
        {
            args.as_object_mut()
                .unwrap()
                .remove("pending_safety_checks");
        }
        crate::profiles::warm::digest(&args)
    }
}

pub(super) fn function_call(item: &Value) -> Option<Value> {
    let action = from_call(item)?;
    Some(
        json!({"type":"function_call","name":action.name,"arguments":action.arguments(item).to_string(),"call_id":item["call_id"]}),
    )
}
pub(super) fn validate_result(item: &Value) -> Result<()> {
    let out = &item["output"];
    let valid = match item["type"].as_str() {
        Some("computer_call_output") => {
            if out["type"] != "computer_screenshot"
                || !valid_checks(&item["acknowledged_safety_checks"])
            {
                return Err(invalid("电脑操作结果必须包含截图和有效的安全确认。"));
            }
            crate::media::response_image(
                out["image_url"]
                    .as_str()
                    .ok_or_else(|| invalid("电脑操作需回传内嵌截图。"))?,
            )?;
            out["detail"].is_null()
                || matches!(
                    out["detail"].as_str(),
                    Some("original" | "high" | "low" | "auto")
                )
        }
        Some("shell_call_output") => out.as_array().is_some_and(|v| {
            v.iter().all(|s| {
                s["stdout"].is_string()
                    && s["stderr"].is_string()
                    && (s["outcome"]["type"] == "timeout"
                        || (s["outcome"]["type"] == "exit" && s["outcome"]["exit_code"].is_i64()))
            })
        }),
        Some("local_shell_call_output") => out.is_string(),
        Some("apply_patch_call_output") => {
            matches!(item["status"].as_str(), Some("completed" | "failed"))
                && (out.is_null() || out.is_string())
        }
        _ => false,
    };
    if !valid {
        return Err(invalid("客户端操作结果格式无效。"));
    }
    Ok(())
}
pub(super) fn function_result(item: &Value) -> Value {
    let mut result = json!({"type":"function_call_output","call_id":item["call_id"]});
    result["output"] = result_content(item);
    result
}

// The callback and its later raw echo must use the same representation.
pub(super) fn result_content(item: &Value) -> Value {
    let out = &item["output"];
    match item["type"].as_str() {
        Some("video_metadata_call_output" | "video_read_call_output") => video::content(out),
        Some("computer_call_output") => {
            let mut parts = vec![];
            if let Some(checks) = item["acknowledged_safety_checks"]
                .as_array()
                .filter(|v| !v.is_empty())
            {
                parts.push(json!({"type":"input_text","text":json!({"acknowledged_safety_checks":checks}).to_string()}));
            }
            let mut image = json!({"type":"input_image","image_url":out["image_url"]});
            if !out["detail"].is_null() {
                image["detail"] = out["detail"].clone();
            }
            parts.push(image);
            Value::Array(parts)
        }
        Some("local_shell_call_output") => out.clone(),
        _ => {
            let mut result = json!({"output":out});
            for key in ["status", "max_output_length"] {
                if let Some(value) = item.get(key) {
                    result[key] = value.clone();
                }
            }
            json!(result.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::responses::{Request, continuation, events::Output, request, tool_catalog};
    const PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAIAAACQkWg2AAAAFUlEQVR4nGNgYPhPIhrVMKph2GoAAJLb/wFh5Z4RAAAAAElFTkSuQmCC";
    #[test]
    fn client_action_calls_keep_type_callback_and_replay_links() {
        for (t, args, kind, mut result) in [
            (
                json!({"type":"computer"}),
                json!({"actions":[{"type":"screenshot"},{"type":"click","button":"left","x":1,"y":2}],"pending_safety_checks":[]}),
                "computer_call",
                json!({"output":{"type":"computer_screenshot","image_url":PNG,"detail":"original"}}),
            ),
            (
                json!({"type":"computer_use_preview","display_width":100,"display_height":200,"environment":"browser"}),
                json!({"action":{"type":"screenshot"},"pending_safety_checks":[{"id":"check1","message":"review"}]}),
                "computer_call",
                json!({"output":{"type":"computer_screenshot","image_url":PNG},"acknowledged_safety_checks":[{"id":"check1"}]}),
            ),
            (
                json!({"type":"shell","environment":{"type":"local"}}),
                json!({"action":{"commands":["test"]}}),
                "shell_call",
                json!({"output":[{"stdout":"ok","stderr":"","outcome":{"type":"exit","exit_code":0}}]}),
            ),
            (
                json!({"type":"local_shell"}),
                json!({"action":{"type":"exec","command":["test"]}}),
                "local_shell_call",
                json!({"output":"ok"}),
            ),
            (
                json!({"type":"apply_patch"}),
                json!({"operation":{"type":"update_file","path":"example","diff":"test"}}),
                "apply_patch_call",
                json!({"output":"declined","status":"failed"}),
            ),
        ] {
            let r = Request::parse(
                json!({"model":"m","tools":[t,{"type":"function","name":"echo"}],"input":"test"}),
            )
            .unwrap();
            let name = r.dynamic_tools()[0]["name"].clone();
            let mut output = Output::new(&r);
            let evt = json!({"method":"rawResponseItem/completed","params":{"item":{"type":"function_call","name":name,"namespace":"functions","call_id":"c","id":"fc_one","arguments":args.to_string()}}});
            let events = output.consume(&evt, &r).unwrap();
            assert_eq!(events.len(), 2);
            assert_eq!(events[0]["item"]["type"], kind);
            let call = events[1]["item"].clone();
            assert_eq!(call["call_id"], "c");
            assert_eq!(call["type"], kind);
            assert!(call.get("name").is_none());
            assert!(output.can_retain_tools());
            let cb = continuation::callback(
                &r,
                &json!({"id":1,"params":{"tool":name,"callId":"c","arguments":args}}),
            )
            .unwrap();
            assert!(continuation::calls_match(&[cb], output.items()));
            result["type"] = json!(format!("{kind}_output"));
            if kind == "local_shell_call" {
                result["id"] = call["id"].clone();
            } else {
                result["call_id"] = json!("c");
            }
            let mut history = request::normalize_input(json!([call, result])).unwrap();
            request::resolve_local_ids(&mut history).unwrap();
            request::validate_history(&history).unwrap();
            if t["type"] == "computer_use_preview" {
                let mut wrong = history.clone();
                wrong[1]["acknowledged_safety_checks"][0]["id"] = json!("different");
                assert!(request::validate_history(&wrong).is_err());
            }
            let wire = tool_catalog::native_history_with_catalog(&history, false, &r.tools);
            assert_eq!(wire[0]["type"], "function_call");
            assert_eq!(wire[0]["name"], name);
            assert_eq!(wire[1]["type"], "function_call_output");
            assert_eq!(wire[1]["call_id"], "c");
            assert!(wire[0].get("id").is_none());
            if kind == "computer_call" {
                assert!(wire[1]["output"].to_string().contains(PNG));
            }
            history[1]["type"] = json!("function_call_output");
            assert!(request::validate_history(&history).is_err());
        }
    }

    #[test]
    fn refuses_ambiguous_or_hosted_actions_and_incomplete_results() {
        for tool in [
            json!({"type":"shell","environment":{"type":"container_auto"}}),
            json!({"type":"mcp","server_url":"http://localhost"}),
            json!({"type":"computer_use_preview"}),
            json!({"type":"computer","name":"bad"}),
        ] {
            assert!(Request::parse(json!({"model":"m","input":"test","tools":[tool]})).is_err());
        }
        assert!(Request::parse(json!({"model":"m","input":"test","tools":[{"type":"computer"},{"type":"function","name":"__relay_client_computer"}]})).is_err());
        assert!(request::normalize_input(json!([{"type":"computer_call_output","call_id":"c","output":{"type":"computer_screenshot","image_url":"http://localhost"}}])).is_err());
        assert!(
            request::normalize_input(
                json!([{"type":"computer_call","call_id":"c","actions":[{"type":"click"}]}])
            )
            .is_err()
        );
        let call = json!({"type":"computer_call","call_id":"c","actions":[{"type":"screenshot"}]});
        assert!(request::validate_history(&[call]).is_err());
    }
}

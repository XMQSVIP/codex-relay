//! app-server has no forced tool selector or constrained function decoding.
//! Narrow registration, instruct the model, and verify before delivery.
use super::{Request, invalid};
use crate::error::{Error, Result};
use serde_json::Value;

pub(super) fn supported(choice: &Value) -> bool {
    matches!(choice.as_str(), Some("auto" | "none" | "required"))
        || matches!(
            choice["type"].as_str(),
            Some(
                "function"
                    | "custom"
                    | "shell"
                    | "local_shell"
                    | "apply_patch"
                    | "computer"
                    | "computer_use_preview"
                    | "web_search"
                    | "image_generation"
                    | "tool_search"
                    | "video_read"
            )
        )
}

pub(super) fn select(tools: &mut Vec<Value>, choice: &Value) -> Result<()> {
    if choice.is_object() {
        let named = matches!(choice["type"].as_str(), Some("function" | "custom"));
        let matches = |t: &Value| {
            t["type"] == choice["type"]
                && (!named || (choice["name"].is_string() && t["name"] == choice["name"]))
        };
        let bare = tools.iter().any(matches) && choice["namespace"].is_null();
        tools.retain_mut(|t| {
            if !named || bare {
                return matches(t);
            }
            if t["type"] != "namespace"
                || (!choice["namespace"].is_null() && t["name"] != choice["namespace"])
            {
                return false;
            }
            let members = t["tools"].as_array_mut().unwrap();
            members.retain(matches);
            !members.is_empty()
        });
        if tools.len() != 1 {
            return Err(invalid("tool_choice 必须唯一匹配当前声明的工具。"));
        }
    }
    if tools.is_empty() && choice == "required" {
        return Err(invalid("tool_choice=required 需要声明可调用的工具。"));
    }
    Ok(())
}
pub(super) fn instructions(r: &Request, out: &mut String, use_responses_lite: bool) {
    if r.tool_choice == "required" || r.tool_choice.is_object() {
        out.push_str(
            "\nYou must call a registered tool in this response. Do not answer with text alone.",
        );
    }
    if r.tool_choice == "none" || r.tools.is_empty() {
        return;
    }
    // Core forces parallel_tool_calls=false on Responses Lite. Do not repeat
    // that setting in the prompt. Output::client_call_id still enforces it locally.
    // Permission to use multiple tools is not a request to change native scheduling.
    if r.parallel_tool_calls == Some(false) && !use_responses_lite {
        out.push_str(
            "\nMake at most one client tool call in this response. Wait for its result before the next call.",
        );
    }
}
fn member<'a>(tools: &'a [Value], ns: Option<&str>, name: &str) -> Option<&'a Value> {
    let tools = match ns {
        Some(ns) => tools
            .iter()
            .find(|t| t["type"] == "namespace" && t["name"] == ns)?["tools"]
            .as_array()?,
        None => tools,
    };
    tools
        .iter()
        .find(|t| t["type"] == "function" && t["name"] == name)
}
pub(super) fn check_arguments(
    r: &Request,
    ns: Option<&str>,
    name: &str,
    parse: impl FnOnce() -> Result<Value>,
) -> Result<()> {
    if let Some(tool) = member(&r.tools, ns, name).filter(|t| t["strict"] == true) {
        let err = || {
            Error::new(
                "UPSTREAM_INVALID_RESPONSE",
                "strict 函数参数不符合声明的 JSON Schema，未交付执行。",
            )
        };
        let args = parse()?;
        // No remote/file resolvers are compiled into this validator.
        let validator = jsonschema::options()
            .offline()
            .with_pattern_options(jsonschema::PatternOptions::regex().size_limit(2 * 1024 * 1024))
            .build(&tool["parameters"])
            .map_err(|_| invalid("strict 函数的 JSON Schema 无效或包含无法解析的引用。"))?;
        if !args.is_object() || !validator.is_valid(&args) {
            return Err(err());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::responses::events::Output;
    use serde_json::json;
    fn raw(name: &str, args: Value, id: &str) -> Value {
        json!({"method":"rawResponseItem/completed","params":{"item":{"type":"function_call","name":name,"call_id":id,"id":id,"arguments":args.to_string()}}})
    }
    #[test]
    fn serial_delivery_is_enforced_even_without_the_text_hint() {
        let mut request = Request::parse(json!({
            "model":"m", "input":"test", "instructions":"keep caller text",
            "tools":[{"type":"function","name":"echo"}], "parallel_tool_calls":false
        }))
        .unwrap();
        let instructions = |r: &Request, lite| {
            let mut params = json!({"config":{}});
            r.apply_thread_for_model(&mut params, lite);
            params["developerInstructions"].as_str().unwrap().to_owned()
        };
        assert_eq!(instructions(&request, true), "keep caller text");
        assert!(instructions(&request, false).contains("at most one"));
        let mut output = Output::new(&request);
        output
            .consume(&raw("echo", json!({}), "a"), &request)
            .unwrap();
        assert!(
            output
                .consume(&raw("echo", json!({}), "b"), &request)
                .is_err()
        );
        assert_eq!(output.items().len(), 1);
        request.tool_choice = json!("required");
        assert!(instructions(&request, true).contains("must call"));
        request.tool_choice = json!("none");
        assert_eq!(instructions(&request, false), "keep caller text");
        request.tool_choice = json!("auto");
        request.parallel_tool_calls = Some(true);
        assert_eq!(instructions(&request, true), "keep caller text");
        assert_eq!(instructions(&request, false), "keep caller text");
        request.tools.clear();
        assert_eq!(instructions(&request, false), "keep caller text");
    }

    #[test]
    fn forced_choice_restricts_registration_and_delivery() {
        let choice = json!({"type":"function","name":"chosen"});
        let r=Request::parse(json!({"model":"m","input":[{"type":"additional_tools","role":"developer","tools":[{"type":"function","name":"chosen"},{"type":"function","name":"other"}]}],"parallel_tool_calls":false,"tool_choice":choice})).unwrap();
        let r = r.with_history(&r.input).unwrap();
        assert_eq!(r.dynamic_tools().len(), 1);
        assert_eq!(r.dynamic_tools()[0]["name"], "chosen");
        assert_eq!(r.native_input(&r.input, None)[0]["tools"], json!([]));
        assert!(
            Output::new(&r)
                .consume(&raw("other", json!({}), "a"), &r)
                .is_err()
        );
        let mut output = Output::new(&r);
        output.consume(&raw("chosen", json!({}), "a"), &r).unwrap();
        assert!(output.consume(&raw("chosen", json!({}), "b"), &r).is_err());
        assert_eq!(output.items().len(), 1);
        let response = output.created();
        assert_eq!(response[0]["response"]["tool_choice"], choice);
        assert_eq!(response[0]["response"]["parallel_tool_calls"], false);
        assert_eq!(
            response[0]["response"]["tools"].as_array().unwrap().len(),
            2
        );
        let r=Request::parse(json!({"model":"m","input":"test","tools":[{"type":"function","name":"echo"}],"tool_choice":"required"})).unwrap();
        let mut output = Output::new(&r);
        output.consume(&json!({"method":"rawResponseItem/completed","params":{"item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"no call"}]}}}),&r).unwrap();
        assert!(output.completed().is_err());
    }
    #[test]
    fn strict_checks_json_schema_before_any_argument_event() {
        let schema = json!({"type":"object","properties":{"n":{"type":"integer","minimum":1}},"required":["n"],"additionalProperties":false});
        for strict in [true, false] {
            let r=Request::parse(json!({"model":"m","input":"hi","tools":[{"type":"function","name":"echo","parameters":schema,"strict":strict}]})).unwrap();
            for args in [
                json!({"n":"1"}),
                json!({"n":0}),
                json!({"n":1,"extra":"bad"}),
                json!({}),
            ] {
                let mut out = Output::new(&r);
                assert_eq!(out.consume(&raw("echo", args, "c"), &r).is_err(), strict);
                assert_eq!(out.items().is_empty(), strict);
            }
            assert!(
                Output::new(&r)
                    .consume(&raw("echo", json!({"n":1}), "c"), &r)
                    .is_ok()
            );
        }
        let r=Request::parse(json!({"model":"m","input":"hi","tools":[{"type":"function","name":"echo","parameters":{"$ref":"https://example.invalid/external"},"strict":true}]})).unwrap();
        assert!(
            Output::new(&r)
                .consume(&raw("echo", json!({}), "c"), &r)
                .is_err()
        );
    }
}

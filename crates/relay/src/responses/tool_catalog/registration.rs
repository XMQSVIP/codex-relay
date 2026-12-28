use super::{SEARCH_NAME, alias, merge};
use crate::{
    error::Result,
    responses::{client_actions, compatibility, invalid, search},
};
use serde_json::{Value, json};

pub(in crate::responses) fn parse(value: &Value) -> Result<Vec<Value>> {
    parse_owned(value.clone())
}

pub(in crate::responses) fn parse_owned(mut value: Value) -> Result<Vec<Value>> {
    compatibility::tools(&mut value)?;
    if value.is_null() {
        return Ok(vec![]);
    }
    let tools = value
        .as_array()
        .ok_or_else(|| invalid("tools 必须是数组。"))?;
    validate_custom(tools)?;
    let mut registrations = functions(tools, None);
    // Validate dotted Responses names through a safe surrogate. The native
    // protocol itself retains its original identifier rules.
    fn prepare(batch: &mut [Value]) -> Result<()> {
        for tool in batch {
            if tool["type"] == "function" {
                if tool["strict"] == true {
                    tool["strict"] = json!(false);
                }
                if let Some(name) = tool["name"].as_str().filter(|n| n.contains('.')) {
                    if name.len() > 128
                        || !name.split('.').all(|s| {
                            !s.is_empty()
                                && s.bytes()
                                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
                        })
                    {
                        return Err(invalid("函数名无效。"));
                    }
                    // A dot cannot occur in the native alphabet. Use a
                    // temporary valid name only for shared schema checks.
                    tool["name"] = json!(alias(name));
                }
            } else if let Some(nested) = tool.get_mut("tools").and_then(Value::as_array_mut) {
                prepare(nested)?;
            }
        }
        Ok(())
    }
    prepare(&mut registrations)?;
    let normalized = crate::protocol_tools::parse_catalog(&Value::Array(registrations), None)?;
    Ok(restore_custom(normalized, tools))
}

fn validate_custom(tools: &[Value]) -> Result<()> {
    for tool in tools {
        if let Some(action) = client_actions::definition(tool) {
            action.validate(tool)?;
        }
        match tool["type"].as_str() {
            Some("mcp") => {
                return Err(invalid(
                    "远程 MCP 需要同组支持该协议的 API Key 直连账户，或由客户端注册 MCP 函数。",
                ));
            }
            Some("web_search") => search::validate(tool)?,
            Some("tool_search") => {
                if tool["execution"] != "client" {
                    return Err(invalid(
                        "原生线路支持 execution=client 的 tool_search，服务端工具搜索需要支持该协议的 API Key 直连账户。",
                    ));
                }
                if !tool["parameters"].is_null() && !tool["parameters"].is_object() {
                    return Err(invalid("tool_search.parameters 必须是对象。"));
                }
            }
            Some("namespace") => {
                if let Some(members) = tool["tools"].as_array() {
                    if members
                        .iter()
                        .any(|m| client_actions::definition(m).is_some())
                    {
                        return Err(invalid(
                            "视频读取、电脑、终端和补丁工具应在工具目录顶层声明。",
                        ));
                    }
                    validate_custom(members)?;
                }
            }
            Some("custom") => {
                let format = &tool["format"];
                if format.is_null() {
                    continue;
                }
                let valid = match format["type"].as_str() {
                    Some("text") => format.as_object().is_some_and(|m| m.len() == 1),
                    Some("grammar") => {
                        format.as_object().is_some_and(|m| m.len() == 3)
                            && matches!(format["syntax"].as_str(), Some("lark" | "regex"))
                            && format["definition"].as_str().is_some_and(|s| !s.is_empty())
                    }
                    _ => false,
                };
                if !valid {
                    return Err(invalid(
                        "custom.format 必须是 text 或有效的 lark/regex grammar。",
                    ));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn restore_custom(normalized: Vec<Value>, original: &[Value]) -> Vec<Value> {
    normalized
        .into_iter()
        .zip(original)
        .map(|(mut tool, original)| {
            if original["type"] == "web_search" || client_actions::definition(original).is_some() {
                tool = original.clone();
            } else if original["type"] == "custom" || original["type"] == "tool_search" {
                tool = original.clone();
                if tool["description"].is_null() {
                    tool["description"] = json!("");
                }
            } else if tool["type"] == "function" {
                tool["name"] = original["name"].clone();
                if original["strict"] == true {
                    tool["strict"] = json!(true);
                }
            } else if tool["type"] == "namespace" {
                tool["tools"] = restore_custom(
                    tool["tools"].as_array().unwrap().clone(),
                    original["tools"].as_array().unwrap(),
                )
                .into();
            }
            tool
        })
        .collect()
}

pub(in crate::responses) fn functions(tools: &[Value], namespace: Option<&str>) -> Vec<Value> {
    tools
        .iter()
        .map(|tool| as_function(tool, namespace))
        .collect()
}

fn as_function(tool: &Value, namespace: Option<&str>) -> Value {
    if let Some(action) = client_actions::definition(tool) {
        return action.function(tool);
    }
    match tool["type"].as_str() {
        Some("web_search") => json!({"type":"web_search"}),
        Some("tool_search") => search_function(tool),
        Some("namespace") => {
            let mut tool = tool.clone();
            if let Some(members) = tool["tools"].as_array() {
                tool["tools"] = functions(members, tool["name"].as_str()).into();
            }
            tool
        }
        Some("custom") => custom_function(tool, namespace),
        _ => tool.clone(),
    }
}

fn search_function(tool: &Value) -> Value {
    let parameters = if tool["parameters"].is_null() {
        json!({
            "type": "object",
            "properties": {"query": {"type": "string"}},
            "required": ["query"]
        })
    } else {
        tool["parameters"].clone()
    };
    json!({
        "type": "function",
        "name": SEARCH_NAME,
        "description": tool["description"],
        "strict": false,
        "parameters": parameters
    })
}

const EXEC_HEADER: &str = r#"Call this function with exactly {"input":"..."}. Write the input key only once and put all JavaScript in that one string. Optional yield_time_ms and max_output_tokens belong inside its first-line comment, as in this example.
{"input":"// @exec: {\"yield_time_ms\": 10000, \"max_output_tokens\": 1000}\ntext(42)"}
The following instructions and grammar describe the decoded input string."#;

pub(super) fn code_mode_exec(tool: &Value) -> bool {
    let original = tool["description"].as_str().unwrap_or("");
    tool["type"] == "custom"
        && tool["name"] == "exec"
        && tool["format"]["syntax"] == "lark"
        && tool["format"]["definition"]
            .as_str()
            .is_some_and(|s| s.contains("@exec:"))
        && original.contains("JavaScript")
        && original.contains("yield_time_ms")
        && original.contains("max_output_tokens")
}

fn custom_function(tool: &Value, namespace: Option<&str>) -> Value {
    let original = tool["description"].as_str().unwrap_or("");
    let code_mode = namespace == Some("functions") && code_mode_exec(tool);
    // The desktop description embeds a potentially large nested tool catalog.
    // Explain the function envelope before it, and scope the original freeform
    // instruction to the decoded string in this native copy only.
    let mut description = if code_mode {
        let body = original.replacen(
            "- Accepts raw JavaScript source text, not JSON, quoted strings, or markdown code fences.",
            "- The decoded input string contains raw JavaScript without extra quotes or Markdown fences.",
            1,
        );
        format!("{EXEC_HEADER}\n{body}")
    } else {
        original.to_owned()
    };
    if tool["format"]["type"] == "grammar" {
        description.push_str(&format!(
            "\nInput grammar ({}):\n{}",
            tool["format"]["syntax"].as_str().unwrap_or(""),
            tool["format"]["definition"].as_str().unwrap_or("")
        ));
    }
    // The client's grammar describes the text inside the wrapper, not the
    // function arguments. Keep this explicit even with no previous calls.
    if !code_mode {
        description.push_str(
            "\nCall this function with exactly {\"input\":\"...\"}. Put the complete freeform text verbatim in the input string. The tool's format rules apply to that string only.",
        );
    }
    // Keep invalid names/descriptions visible to the shared validator.
    let description = if !tool["description"].is_null() && !tool["description"].is_string() {
        tool["description"].clone()
    } else {
        json!(description)
    };
    let input_description = if code_mode {
        "The complete JavaScript source, including any // @exec: comment. This is the only argument."
    } else {
        "The complete freeform tool input, verbatim. This is the only argument."
    };
    let mut value = json!({
        "type": "function",
        "name": tool["name"],
        "description": description,
        "parameters": {
            "type": "object",
            "properties": {"input": {
                "type": "string",
                "description": input_description
            }},
            "required": ["input"],
            "additionalProperties": false
        },
        "strict": false
    });
    if !tool["defer_loading"].is_null() {
        value["defer_loading"] = tool["defer_loading"].clone();
    }
    value
}

/// Later declarations update only the named namespace members, not its other tools.
pub(in crate::responses) fn resolve(top_level: &[Value], history: &[Value]) -> Result<Vec<Value>> {
    // Request::parse has already normalized and validated the top-level catalog.
    let mut tools = top_level.to_vec();
    let mut merged = false;
    for item in history {
        if item["type"] == "additional_tools" || item["type"] == "tool_search_output" {
            merge(&mut tools, parse(&item["tools"])?);
            merged = true;
        }
    }
    if !merged {
        return Ok(tools);
    }
    // Validate the combined schema as well as each individual batch.
    parse_owned(Value::Array(tools))
}

pub(in crate::responses) fn is_custom(
    tools: &[Value],
    namespace: Option<&str>,
    name: &str,
) -> bool {
    tools.iter().any(|tool| match namespace {
        Some(ns) => {
            tool["type"] == "namespace"
                && tool["name"] == ns
                && tool["tools"]
                    .as_array()
                    .is_some_and(|tools| is_custom(tools, None, name))
        }
        None => tool["type"] == "custom" && tool["name"] == name,
    })
}

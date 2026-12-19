//! Read capability declarations, never arbitrary JSON schemas or caller data.
use crate::operations::Feature;
use serde_json::Value;

/// Only an authorized direct provider can perform hosted work. Never fetch
/// caller URLs, install MCP servers or reinterpret remote tools on this host.
pub(super) fn requires_direct(value: &Value) -> bool {
    fn hosted(tools: &Value) -> bool {
        tools
            .as_array()
            .into_iter()
            .flatten()
            .any(|t| match t["type"].as_str() {
                Some("mcp" | "computer_use" | "browser_use") => true,
                Some("shell") => !t["environment"].is_null() && t["environment"]["type"] != "local",
                Some("tool_search") => t["execution"] != "client",
                _ => false,
            })
    }
    fn remote(image: &Value) -> bool {
        image["file_id"].is_string()
            || image["image_url"]
                .as_str()
                .is_some_and(|s| s.starts_with("https://") || s.starts_with("http://"))
    }
    fn images(parts: &Value) -> bool {
        parts
            .as_array()
            .into_iter()
            .flatten()
            .any(|part| part["type"] == "input_image" && remote(part))
    }
    hosted(&value["tools"])
        || value["input"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|item| match item["type"].as_str() {
                Some(
                    "mcp_call"
                    | "mcp_list_tools"
                    | "mcp_approval_request"
                    | "mcp_approval_response",
                ) => true,
                Some("additional_tools" | "tool_search_output") => hosted(&item["tools"]),
                Some("computer_call_output") => remote(&item["output"]),
                Some("function_call_output" | "custom_tool_call_output") => images(&item["output"]),
                Some("message") | None => images(&item["content"]),
                _ => false,
            })
}
pub(super) fn features(value: &Value) -> Vec<Feature> {
    fn add(features: &mut Vec<Feature>, feature: Feature) {
        if !features.contains(&feature) {
            features.push(feature);
        }
    }
    fn tools(value: &Value, features: &mut Vec<Feature>) {
        for tool in value.as_array().into_iter().flatten() {
            match tool["type"].as_str() {
                Some("web_search" | "web_search_preview") => add(features, Feature::WebSearch),
                Some("image_generation") => add(features, Feature::ImageGeneration),
                Some("namespace") => tools(&tool["tools"], features),
                _ => {}
            }
        }
    }
    fn content(value: &Value, features: &mut Vec<Feature>) {
        for part in value.as_array().into_iter().flatten() {
            if part["type"] == "input_image" {
                add(features, Feature::ImageInput);
            }
        }
    }
    let mut features = vec![];
    tools(&value["tools"], &mut features);
    for item in value["input"].as_array().into_iter().flatten() {
        match item["type"].as_str() {
            Some("additional_tools" | "tool_search_output") => tools(&item["tools"], &mut features),
            Some("message") => content(&item["content"], &mut features),
            None if item["role"].is_string() => content(&item["content"], &mut features),
            Some("function_call_output" | "custom_tool_call_output") => {
                content(&item["output"], &mut features)
            }
            Some("computer_call_output" | "input_image") => add(&mut features, Feature::ImageInput),
            _ => {}
        }
    }
    features
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn direct_transport_checks_protocol_positions_only() {
        for v in [
            json!({"tools":[{"type":"mcp"}]}),
            json!({"input":[{"type":"additional_tools","tools":[{"type":"tool_search","execution":"server"}]}]}),
            json!({"input":[{"type":"mcp_approval_response","approve":false}]}),
            json!({"input":[{"type":"computer_call_output","output":{"type":"computer_screenshot","image_url":"https://example.invalid/1.png"}}]}),
        ] {
            assert!(requires_direct(&v));
        }
        for v in [
            json!({"tools":[{"type":"function","name":"f","parameters":{"type":"mcp"}}]}),
            json!({"tools":[{"type":"tool_search","execution":"client"},{"type":"shell","environment":{"type":"local"}},{"type":"computer"}]}),
            json!({"input":[{"type":"computer_call_output","output":{"type":"computer_screenshot","image_url":"data:image/png;base64,abc"}}]}),
        ] {
            assert!(!requires_direct(&v));
        }
    }
    #[test]
    fn schema_metadata_and_tool_arguments_are_not_declarations() {
        let trap = json!({"type":"web_search","nested":{"type":"image_generation"},"content":[{"type":"input_image"}]});
        let value = json!({"metadata":trap,"text":{"format":{"schema":trap}},"tools":[{"type":"function","name":"f","parameters":trap}],"input":[{"type":"function_call","arguments":trap},{"type":"function_call_output","output":[{"type":"input_text","text":trap}]}]});
        assert!(features(&value).is_empty());
    }
    #[test]
    fn protocol_tools_and_media_remain_capability_checked() {
        for value in [
            json!({"tools":[{"type":"web_search_preview"},{"type":"image_generation"}],"input":[{"role":"user","content":[{"type":"input_image"}]}]}),
            json!({"input":[{"type":"additional_tools","tools":[{"type":"namespace","tools":[{"type":"web_search"}]}]},{"type":"tool_search_output","tools":[{"type":"image_generation"}]},{"type":"function_call_output","output":[{"type":"input_image"}]}]}),
        ] {
            let found = features(&value);
            for feature in [
                Feature::WebSearch,
                Feature::ImageGeneration,
                Feature::ImageInput,
            ] {
                assert!(found.contains(&feature));
            }
        }
    }
}

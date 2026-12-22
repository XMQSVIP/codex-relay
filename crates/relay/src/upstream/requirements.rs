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
    fn remote(part: &Value, field: &str) -> bool {
        part["file_id"].is_string()
            || part[field]
                .as_str()
                .is_some_and(|s| s.starts_with("https://") || s.starts_with("http://"))
    }
    fn direct_media(parts: &Value) -> bool {
        parts
            .as_array()
            .into_iter()
            .flatten()
            .any(|part| match part["type"].as_str() {
                Some("input_image") => remote(part, "image_url"),
                Some("input_audio") => remote(part, "audio_url"),
                // A raw video part is a provider extension. Native Codex uses
                // image frames and audio parts in ordinary tool results.
                Some("input_video") => true,
                _ => false,
            })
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
                Some("computer_call_output") => remote(&item["output"], "image_url"),
                Some("function_call_output" | "custom_tool_call_output") => {
                    direct_media(&item["output"])
                }
                Some("message") | None => direct_media(&item["content"]),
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
            match part["type"].as_str() {
                Some("input_image") => add(features, Feature::ImageInput),
                Some("input_audio") => add(features, Feature::AudioInput),
                Some("input_video_reference") if part["execution"] == "server" => {
                    add(features, Feature::ImageInput);
                    add(features, Feature::AudioInput);
                }
                Some("input_video") => {
                    add(features, Feature::ImageInput);
                    add(features, Feature::AudioInput);
                }
                _ => {}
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
            Some("video_read_call_output") => {
                let (frames, audio) = crate::media::video_media(&item["output"]);
                if frames {
                    add(&mut features, Feature::ImageInput);
                }
                if audio {
                    add(&mut features, Feature::AudioInput);
                }
            }
            Some("input_audio") => add(&mut features, Feature::AudioInput),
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
    fn video_reads_check_media_without_forcing_a_direct_route() {
        for execution in ["client", "server"] {
            let field = if execution == "client" {
                "video_id"
            } else {
                "file_id"
            };
            let reference =
                json!({"type":"input_video_reference","execution":execution,(field):"clip"});
            let body = json!({"tools":[{"type":"video_read","execution":execution}],
                "input":[{"role":"user","content":[reference]}]});
            assert!(!requires_direct(&body));
            if execution == "server" {
                assert_eq!(features(&body), [Feature::ImageInput, Feature::AudioInput]);
            } else {
                assert!(features(&body).is_empty());
            }
        }
        let output = json!({"type":"video_read_call_output","output":{
            "frames":[{"image_url":"data:image/png;base64,..."}],
            "audio":{"audio_url":"data:audio/wav;base64,..."}}});
        assert_eq!(
            features(&json!({"input":[output]})),
            [Feature::ImageInput, Feature::AudioInput]
        );
        assert!(
            features(&json!({"tools":[{"type":"function","parameters":{"examples":[output]}}]}))
                .is_empty()
        );
    }
    #[test]
    fn audio_and_video_requirements_only_apply_at_content_positions() {
        let audio = json!({"type":"input_audio","audio_url":"data:audio/wav;base64,..."});
        let video = json!({"type":"input_video","video_url":"data:video/mp4;base64,..."});
        for part in [
            json!({"type":"input_audio","file_id":"file-a"}),
            json!({"type":"input_audio","audio_url":"https://example.invalid/clip.mp3"}),
            video.clone(),
        ] {
            for item in [
                json!({"role":"user","content":[part]}),
                json!({"type":"custom_tool_call_output","output":[part]}),
            ] {
                let value = json!({"input":[item]});
                assert!(requires_direct(&value));
                assert!(features(&value).contains(&Feature::AudioInput));
            }
        }
        let value = json!({"input":[{"type":"function_call_output","output":[audio, audio]}]});
        assert!(!requires_direct(&value));
        assert_eq!(features(&value), [Feature::AudioInput]);
        let schema = json!({"tools":[{"type":"function","parameters":{"examples":[audio,video]}}]});
        assert!(!requires_direct(&schema));
        assert!(features(&schema).is_empty());
    }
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

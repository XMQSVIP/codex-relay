//! Timing predicates only. Never filter or synthesize downstream events here.
use serde_json::Value;

fn nonempty(value: &Value) -> bool {
    value.as_str().is_some_and(|s| !s.is_empty())
}

fn part(value: &Value) -> bool {
    match value["type"].as_str() {
        Some("output_text" | "summary_text" | "reasoning_text" | "text") => {
            nonempty(&value["text"])
        }
        Some("refusal") => nonempty(&value["refusal"]),
        _ => false,
    }
}

pub(super) fn has_content(kind: &str, event: &Value) -> bool {
    match kind {
        "response.output_text.delta"
        | "response.reasoning_text.delta"
        | "response.reasoning_summary_text.delta"
        | "response.refusal.delta"
        | "response.function_call_arguments.delta"
        | "response.custom_tool_call_input.delta" => nonempty(&event["delta"]),
        "response.image_generation_call.partial_image" => {
            // Check the first fragment without allocating a second image buffer.
            event["partial_image_b64"].as_str().is_some_and(|s| {
                let mut reader = base64::read::DecoderReader::new(
                    s.as_bytes(),
                    &base64::engine::general_purpose::STANDARD,
                );
                std::io::copy(&mut reader, &mut std::io::sink()).is_ok_and(|n| n > 0)
            })
        }
        "response.output_text.done"
        | "response.reasoning_text.done"
        | "response.reasoning_summary_text.done" => nonempty(&event["text"]),
        "response.refusal.done" => nonempty(&event["refusal"]),
        "response.function_call_arguments.done" => nonempty(&event["arguments"]),
        "response.custom_tool_call_input.done" => nonempty(&event["input"]),
        "response.content_part.done" | "response.reasoning_summary_part.done" => {
            part(&event["part"])
        }
        _ => false,
    }
}

// Some providers only send output_item.done or the terminal output array.
// An empty envelope, opaque reasoning metadata or tool results are not output.
pub(super) fn has_item(item: &Value) -> bool {
    if !item["error"].is_null() || (!item["status"].is_null() && item["status"] != "completed") {
        return false;
    }
    let parts = |v: &Value| v.as_array().is_some_and(|a| a.iter().any(part));
    let call = nonempty(&item["call_id"]);
    match item["type"].as_str() {
        Some("message") => item["role"] == "assistant" && parts(&item["content"]),
        Some("reasoning") => parts(&item["summary"]) || parts(&item["content"]),
        Some("function_call") => call && nonempty(&item["name"]) && nonempty(&item["arguments"]),
        Some("custom_tool_call") => call && nonempty(&item["name"]) && nonempty(&item["input"]),
        Some("tool_search_call") => call && item["arguments"].is_object(),
        Some("video_metadata_call" | "video_read_call") => call,
        Some("computer_call" | "shell_call" | "local_shell_call") => {
            call && item["action"].is_object()
        }
        Some("apply_patch_call") => call && item["operation"].is_object(),
        Some("web_search_call") => item["status"] == "completed" && item["action"].is_object(),
        Some("image_generation_call") => item["status"] == "completed" && nonempty(&item["result"]),
        _ => false,
    }
}

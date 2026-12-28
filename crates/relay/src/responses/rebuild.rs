//! Bounded HTTP prefix compaction for oversized Codex histories on a cold rebuild.
use super::Request;
use serde_json::Value;
use std::collections::HashSet;

pub(crate) struct RebuildPrefix {
    pub cut: usize,
    pub item: Value,
    pub digest: [u8; 32],
    pub usage: Option<crate::streaming::Usage>,
}

impl Request {
    pub(crate) fn rebuild_cut(
        &self,
        history: &[Value],
        defaults: &crate::native_catalog::ResponseDefaults,
    ) -> Option<usize> {
        if !defaults.remote_compaction
            || !self.codex_turn()
            || self.compact
            || !self.isolated_tools()
            || !self.omitted.is_empty()
            || self.json_object()
            || self.cyber_access_program.is_some()
        {
            return None;
        }
        split(history, defaults.context_window?)
    }
}

// Follow Codex's coarse model-visible byte estimate. This is a planning
// heuristic only, never a usage record or a reason to reject a request.
fn content_bytes(value: &Value) -> Option<u64> {
    if let Some(text) = value.as_str() {
        return Some(text.len() as u64);
    }
    value.as_array()?.iter().try_fold(0u64, |sum, part| {
        sum.checked_add(match part["type"].as_str()? {
            "input_text" | "output_text" => part["text"].as_str()?.len() as u64,
            // Original images use a maximum of 10,000 32px patches. Do not
            // decode images or count base64 as model-visible text here.
            "input_image" if part["detail"] == "original" => 40000,
            "input_image" => 7373,
            _ => return None,
        })
    })
}

fn split(items: &[Value], window: u64) -> Option<usize> {
    let budget = window.checked_mul(9)? / 10;
    let mut tokens = 0u64;
    let mut calls = HashSet::new();
    let mut boundaries = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let mut boundary = false;
        let bytes = match item["type"].as_str()? {
            "message" => {
                if item["role"] == "assistant" {
                    boundary = true;
                } else if item["role"] == "user" && !calls.is_empty() {
                    return None;
                }
                content_bytes(&item["content"])?
            }
            "reasoning" => item["encrypted_content"]
                .as_str()
                .map_or(0, |s| (s.len() as u64 * 3 / 4).saturating_sub(650)),
            "function_call" | "custom_tool_call" => {
                if !calls.insert(item["call_id"].as_str()?) {
                    return None;
                }
                item["arguments"]
                    .as_str()
                    .or_else(|| item["input"].as_str())?
                    .len() as u64
            }
            "function_call_output" | "custom_tool_call_output" => {
                if !calls.remove(item["call_id"].as_str()?) {
                    return None;
                }
                boundary = true;
                content_bytes(&item["output"])?
            }
            "additional_tools" | "configuration_update" => 0,
            _ => return None,
        };
        tokens = tokens.checked_add(bytes.div_ceil(4))?;
        if boundary && calls.is_empty() && tokens <= budget {
            boundaries.push((i + 1, tokens));
        }
    }
    if !calls.is_empty() || tokens <= window {
        return None;
    }
    // Always retain the live input. Only split complete exchanges, and only
    // when both halves have room. Larger or opaque histories stay native.
    boundaries
        .into_iter()
        .filter(|(i, n)| *i < items.len() && tokens - n <= budget)
        .min_by_key(|(_, n)| n.abs_diff(tokens / 2))
        .map(|(i, _)| i)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_split_oversized_supported_history_at_a_complete_exchange() {
        let mut items = vec![
            json!({"type":"message","role":"user","content":[{"type":"input_image","detail":"original"}]}),
            json!({"type":"function_call","call_id":"a","arguments":"{}"}),
            json!({"type":"function_call","call_id":"b","arguments":"{}"}),
            json!({"type":"function_call_output","call_id":"b","output":"ok"}),
            json!({"type":"function_call_output","call_id":"a","output":"ok"}),
            json!({"type":"message","role":"user","content":"q".repeat(36000)}),
        ];
        assert_eq!(split(&items, 16000), Some(5));
        assert_eq!(split(&items, 20000), None);
        assert_eq!(split(&items, 10000), None);
        items.remove(4);
        assert_eq!(split(&items, 16000), None);
        items.insert(
            4,
            json!({"type":"function_call_output","call_id":"not-a","output":"ok"}),
        );
        assert_eq!(split(&items, 16000), None);
        items[4] =
            json!({"type":"function_call_output","call_id":"a","output":[{"type":"input_audio"}]});
        assert_eq!(split(&items, 16000), None);
    }
}

//! Only a self-contained transcript may start a new turn on another account.
//! Never move a live thread, an upstream ID or a pending tool callback.
use super::{client_actions, request, reuse, storage::Binding};
use crate::{
    error::Result,
    operations::{ClientAccess, Operations},
};
use serde_json::Value;

#[derive(Debug, Default)]
pub(crate) struct HistoryInput {
    pub(super) encrypted: Vec<String>,
    pub(super) replay: Option<Box<Replay>>,
}

#[derive(Debug)]
pub(super) struct Replay {
    pub original: Binding,
    pub access: ClientAccess,
    pub keys: Vec<String>,
}

impl HistoryInput {
    pub(crate) fn is_replay(&self) -> bool {
        self.replay.is_some()
    }

    pub(crate) fn len(&self) -> usize {
        self.replay
            .as_ref()
            .map_or(self.encrypted.len(), |r| r.keys.len())
    }

    pub(crate) fn encrypted(keys: Vec<String>) -> Self {
        Self::new(keys, None)
    }

    pub(super) fn new(mut keys: Vec<String>, replay: Option<Replay>) -> Self {
        keys.retain(|key| key.starts_with("encrypted:"));
        Self {
            encrypted: keys,
            replay: replay.map(Box::new),
        }
    }
}

fn inline_content(value: &Value) -> bool {
    value.is_string()
        || value.as_array().is_some_and(|parts| {
            parts.iter().all(|p| match p["type"].as_str() {
                Some("input_text" | "output_text") => p["text"].is_string(),
                Some("encrypted_content") => p["encrypted_content"].is_string(),
                Some("input_image") => p["image_url"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("data:")),
                Some("input_audio") => {
                    p["audio_url"]
                        .as_str()
                        .is_some_and(|s| s.starts_with("data:"))
                        || p["input_audio"]["data"].is_string()
                }
                _ => false,
            })
        })
}

fn self_contained(history: &[Value]) -> bool {
    history.iter().all(|v| {
        if v["execution"] == "server" {
            return false;
        }
        match v["type"].as_str() {
            None | Some("message") => v["role"].is_string() && inline_content(&v["content"]),
            Some("agent_message") => v["author"].is_string() && inline_content(&v["content"]),
            Some("reasoning") => v["summary"].is_array() || v["encrypted_content"].is_string(),
            Some("compaction" | "compaction_summary" | "context_compaction") => {
                v["encrypted_content"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty())
            }
            Some("function_call") => v["name"].is_string() && v["arguments"].is_string(),
            Some("custom_tool_call") => v["name"].is_string() && v["input"].is_string(),
            Some("function_call_output" | "custom_tool_call_output") => {
                v["call_id"].is_string() && inline_content(&v["output"])
            }
            Some("tool_search_call") => v["execution"] == "client" && v["arguments"].is_object(),
            Some("tool_search_output") => v["execution"] == "client" && v["tools"].is_array(),
            Some("local_shell_call" | "shell_call" | "apply_patch_call" | "computer_call") => {
                v["call_id"].is_string()
                    && (v["environment"].is_null() || v["environment"]["type"] == "local")
                    && client_actions::from_call(v).is_some_and(|action| action.valid(v))
            }
            _ if client_actions::is_result(v) => client_actions::validate_result(v).is_ok(),
            Some("configuration_update" | "compaction_trigger") => true,
            Some("additional_tools") => v["tools"].is_array(),
            _ => false,
        }
    }) && request::validate_history(history).is_ok()
}

pub(super) fn paused_replay(
    ops: &Operations,
    access: &ClientAccess,
    binding: Option<&Binding>,
    history: &[Value],
    keys: &[String],
) -> Result<Option<Replay>> {
    let Some(original) = binding else {
        return Ok(None);
    };
    let Some(provider) = ops.paused_response_provider(original.account, access, &original.model)
    else {
        return Ok(None);
    };
    if reuse::provider_digest(&provider)? != original.provider {
        return Err(crate::error::Error::new(
            "RESPONSE_CHAIN_MISMATCH",
            "原响应上游配置已改变，请开始新会话。",
        ));
    }
    if !self_contained(history) {
        return Ok(None);
    }
    Ok(Some(Replay {
        original: original.clone(),
        access: access.clone(),
        keys: keys.to_vec(),
    }))
}

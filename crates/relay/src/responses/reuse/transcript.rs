//! Compare a private projection only. Do not rewrite the transcript sent to the
//! model or saved by a WebSocket client. Persist hashes, never message bodies.
use crate::error::Result;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::borrow::Cow;

pub(super) struct Fingerprint {
    pub exact: [u8; 32],
    pub plain_reply: Option<[u8; 32]>,
    pub count: usize,
    pub checkpoints: Vec<[u8; 16]>,
}

fn remove_empty_array(value: &mut Value, field: &str) {
    if value[field].is_null() || value[field].as_array().is_some_and(Vec::is_empty) {
        value.as_object_mut().unwrap().remove(field);
    }
}

fn canonical(item: &mut Value) {
    // Codex omits empty reasoning content and some display-only metadata
    // on replay. Unknown metadata, cell IDs and execution state stay exact.
    if item["type"] == "reasoning" {
        remove_empty_array(item, "content");
    }
    let field = "internal_chat_message_metadata_passthrough";
    if let Some(metadata) = item.get_mut(field) {
        if let Some(fields) = metadata.as_object_mut() {
            for key in [
                "turn_id",
                "create_time",
                "content_item_kinds",
                "content_item_metadata",
            ] {
                fields.remove(key);
            }
        }
        if metadata.is_null() || metadata.as_object().is_some_and(|m| m.is_empty()) {
            item.as_object_mut().unwrap().remove(field);
        }
    }
    // A completed output may be replayed as an input item without its
    // presentation defaults. Never erase nonempty annotations or a phase.
    if matches!(
        item["type"].as_str(),
        Some("message" | "function_call" | "custom_tool_call")
    ) {
        let fields = item.as_object_mut().unwrap();
        fields.retain(|k, v| {
            !((k == "status" && v == "completed")
                || (v.is_null()
                    && matches!(
                        k.as_str(),
                        "id" | "status"
                            | "phase"
                            | "namespace"
                            | "encrypted_content"
                            | "encrypted_function_args"
                            | "agent"
                    )))
        });
    }
    // Tool results can acquire explicit null optional fields on SDK replay.
    // Keep every real ID, name, namespace, output and opaque field exact.
    if matches!(
        item["type"].as_str(),
        Some("function_call_output" | "custom_tool_call_output")
    ) {
        item.as_object_mut()
            .unwrap()
            .retain(|k, v| !v.is_null() || !matches!(k.as_str(), "id" | "name" | "namespace"));
    }
    if item["type"] == "message" && item["role"] == "assistant" {
        for part in item["content"].as_array_mut().unwrap() {
            if part["type"] == "output_text" {
                remove_empty_array(part, "annotations");
                remove_empty_array(part, "logprobs");
            }
        }
    }
}

// Only a single plain-text assistant reply has an optional display ID.
// Opaque history, tools, reasoning, images and references require exact IDs.
fn plain_message(item: &Value) -> bool {
    item["type"] == "message"
        && item
            .as_object()
            .unwrap()
            .keys()
            .all(|k| matches!(k.as_str(), "type" | "role" | "phase" | "id" | "content"))
        && item["content"].as_array().is_some_and(|parts| {
            !parts.is_empty()
                && parts.iter().all(|part| {
                    matches!(part["type"].as_str(), Some("input_text" | "output_text"))
                        && part.as_object().is_some_and(|m| m.len() == 2)
                })
        })
}

#[cfg(test)]
std::thread_local! {
    pub(super) static FINGERPRINTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn fingerprint<'a>(
    history: impl IntoIterator<Item = &'a Value>,
    output: &'a [Value],
    allow_plain: bool,
    diagnose: bool,
) -> Result<Fingerprint> {
    #[cfg(test)]
    FINGERPRINTS.set(FINGERPRINTS.get() + 1);
    let enabled = crate::native_cache::enabled();
    let history = history.into_iter();
    let mut items = Vec::with_capacity(history.size_hint().0 + output.len());
    for item in history.chain(output) {
        // A normalized user message with these keys is already canonical.
        // Borrow its content, including large data URLs, for exact hashing.
        if item["type"] == "message"
            && item["role"] == "user"
            && item["content"].is_array()
            && item.as_object().is_some_and(|fields| {
                fields.keys().all(|key| {
                    matches!(key.as_str(), "type" | "role" | "content")
                        || (key == "id" && item["id"].is_string())
                })
            })
        {
            items.push(Cow::Borrowed(item));
        } else {
            let normalized =
                super::super::request::normalize_input(Value::Array(vec![item.clone()]))?;
            for mut value in normalized {
                if enabled {
                    canonical(&mut value);
                }
                items.push(Cow::Owned(value));
            }
        }
    }
    if !enabled {
        return Ok(Fingerprint {
            exact: super::digest(&items)?,
            plain_reply: None,
            checkpoints: vec![],
            count: items.len(),
        });
    }
    // Fork the running hash at the last item. Even for clients sending just
    // role/content, all preceding items (including their IDs) must still match.
    let mut sha = Sha256::new();
    let mut plain_reply = None;
    let mut checkpoints = vec![];
    if let Some((last, prior)) = items.split_last_mut() {
        if diagnose && prior.len() >= super::BLOCK {
            // Identical byte stream to serializing the prior slice. Clone the running
            // state only at complete block boundaries. The final item remains exact.
            sha.update(b"[");
            for (i, item) in prior.iter().enumerate() {
                if i > 0 {
                    sha.update(b",");
                }
                serde_json::to_writer(&mut sha, item)?;
                if (i + 1) % super::BLOCK == 0 && checkpoints.len() < 64 {
                    checkpoints.push(sha.clone().finalize()[..16].try_into().unwrap());
                }
            }
            sha.update(b"]");
        } else {
            serde_json::to_writer(&mut sha, prior)?;
        }
        if allow_plain
            && output.len() == 1
            && last["role"] == "assistant"
            && last["id"].is_string()
            && plain_message(last)
            && prior.iter().all(|item| plain_message(item))
        {
            let mut exact = sha.clone();
            serde_json::to_writer(&mut exact, &last)?;
            last.to_mut().as_object_mut().unwrap().remove("id");
            serde_json::to_writer(&mut sha, last)?;
            plain_reply = Some(sha.finalize().into());
            sha = exact;
        } else {
            serde_json::to_writer(&mut sha, last)?;
        }
    }
    Ok(Fingerprint {
        exact: sha.finalize().into(),
        checkpoints,
        plain_reply,
        count: items.len(),
    })
}

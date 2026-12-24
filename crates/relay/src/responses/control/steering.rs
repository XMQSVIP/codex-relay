//! A steer acknowledgement accepts input, but doesn't prove where it landed.
//! Qualify only a single raw user item followed by its correlated client events
//! before any output. Do not retain a second copy of the message.
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[cfg(test)]
#[path = "steering_tests.rs"]
mod tests;

fn text(item: &Value) -> Option<&str> {
    let [part] = item["content"].as_array()?.as_slice() else {
        return None;
    };
    if part["type"] != "input_text" || part.as_object()?.len() != 2 {
        return None;
    }
    part["text"].as_str().filter(|s| !s.is_empty())
}

pub(super) fn plain_text(items: &[Value]) -> Option<&str> {
    let [item] = items else { return None };
    // The RPC carries only the text, never caller IDs, phases or provenance.
    if item["type"] != "message" || item["role"] != "user" || item.as_object()?.len() != 3 {
        return None;
    }
    text(item)
}

type Hash = [u8; 32];
fn hash(text: &str) -> Hash {
    Sha256::digest(text.as_bytes()).into()
}

fn raw(item: &Value, turn: &str) -> Option<Hash> {
    if item["type"] != "message"
        || item.as_object()?.keys().any(|k| {
            !matches!(
                k.as_str(),
                "type" | "role" | "content" | "id" | "internal_chat_message_metadata_passthrough"
            )
        })
    {
        return None;
    }
    let metadata = &item["internal_chat_message_metadata_passthrough"];
    if !metadata.is_null()
        && (metadata["turn_id"] != turn
            || metadata.as_object()?.keys().any(|k| {
                !matches!(
                    k.as_str(),
                    "turn_id" | "create_time" | "content_item_kinds" | "content_item_metadata"
                )
            }))
    {
        return None;
    }
    Some(hash(text(item)?))
}

fn client(item: &Value) -> Option<(Uuid, Hash)> {
    let id = Uuid::parse_str(item["clientId"].as_str()?).ok()?;
    let [part] = item["content"].as_array()?.as_slice() else {
        return None;
    };
    if part["type"] != "text"
        || !part["text_elements"].as_array()?.is_empty()
        || part.as_object()?.len() != 3
    {
        return None;
    }
    Some((id, hash(part["text"].as_str()?)))
}

#[derive(Default)]
pub(in crate::responses) enum Steering {
    #[default]
    Waiting,
    Echo(Hash),
    Started(Uuid, Hash),
    Confirmed(Uuid, Hash),
    Invalid,
}

impl Steering {
    pub(in crate::responses) fn observe(&mut self, method: &str, p: &Value, turn: &str) {
        if matches!(self, Self::Invalid) {
            return;
        }
        let item = &p["item"];
        let kind = item["type"].as_str();
        let confirmed = matches!(self, Self::Confirmed(..));
        *self = match method {
            "rawResponseItem/completed"
                if item["role"] == "user"
                    && p["turnId"] == turn
                    && matches!(self, Self::Waiting) =>
            {
                raw(item, turn).map_or(Self::Invalid, Self::Echo)
            }
            "item/started" | "item/completed"
                if kind == Some("userMessage") && p["turnId"] == turn =>
            {
                match (method, &*self, client(item)) {
                    ("item/started", Self::Echo(expected), Some((id, h))) if *expected == h => {
                        Self::Started(id, h)
                    }
                    ("item/completed", Self::Started(id, h), Some(pair)) if (*id, *h) == pair => {
                        Self::Confirmed(*id, *h)
                    }
                    _ => Self::Invalid,
                }
            }
            "item/started" | "item/completed"
                if confirmed && matches!(kind, Some("agentMessage" | "reasoning")) =>
            {
                return;
            }
            "rawResponseItem/completed"
                if confirmed
                    && (kind == Some("reasoning")
                        || (kind == Some("message") && item["role"] == "assistant")) =>
            {
                return;
            }
            "thread/compacted"
            | "item/tool/call"
            | "item/started"
            | "item/completed"
            | "rawResponseItem/completed" => Self::Invalid,
            _ if !confirmed
                && (method.starts_with("item/") || method == "rawResponse/completed") =>
            {
                Self::Invalid
            }
            _ => return,
        };
    }

    pub(super) fn matches(&self, id: Uuid, items: &[Value]) -> bool {
        matches!(self, Self::Confirmed(client, expected) if *client == id
            && plain_text(items).is_some_and(|s| hash(s) == *expected))
    }
}

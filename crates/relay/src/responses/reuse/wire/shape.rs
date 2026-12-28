//! Bounded layout facts from live RPC output. Never retain text or ciphertext.
use super::METADATA;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::borrow::Cow;

pub(super) fn output_id(item: &Value) -> Option<[u8; 32]> {
    if item["type"] != "reasoning" && !(item["type"] == "message" && item["role"] == "assistant") {
        return None;
    }
    let id = item["id"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 128)?;
    Some(Sha256::digest(id).into())
}

// Each field has one known adapter default. Leave non-default data alone.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub(super) enum Field {
    Missing,
    Null,
    Default,
    Other,
}

impl Field {
    pub(super) fn read(item: &Value, key: &str, default: &Value) -> Self {
        match item.get(key) {
            None => Self::Missing,
            Some(Value::Null) => Self::Null,
            Some(v) if v == default => Self::Default,
            _ => Self::Other,
        }
    }

    pub(super) fn restore(self, item: &mut Cow<'_, Value>, key: &str, default: Value) {
        let current = Self::read(item, key, &default);
        if current == self || current == Self::Other {
            return;
        }
        match self {
            Self::Missing => {
                item.to_mut().as_object_mut().unwrap().remove(key);
            }
            Self::Null => item.to_mut()[key] = Value::Null,
            Self::Default => item.to_mut()[key] = default,
            Self::Other => (),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub(super) enum OutputShape {
    Reasoning {
        content: Field,
        encrypted_content: Field,
        status: Field,
    },
    Message {
        status: Field,
        phase: Field,
        part: Option<TextPart>,
        split: Option<Box<Split>>,
    },
}

impl OutputShape {
    pub(super) fn read(item: &Value) -> Self {
        if item["type"] == "reasoning" {
            return Self::Reasoning {
                content: Field::read(item, "content", &json!([])),
                encrypted_content: Field::read(item, "encrypted_content", &Value::Null),
                status: Field::read(item, "status", &json!("completed")),
            };
        }
        let parts = item["content"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        Self::Message {
            status: Field::read(item, "status", &json!("completed")),
            phase: Field::read(item, "phase", &Value::Null),
            part: match parts {
                [one] => TextPart::read(one),
                _ => None,
            },
            split: Split::read(item, parts).map(Box::new),
        }
    }

    pub(super) fn restore(&self, item: &mut Cow<'_, Value>) {
        match self {
            Self::Reasoning {
                content,
                encrypted_content,
                status,
            } if item["type"] == "reasoning" => {
                content.restore(item, "content", json!([]));
                encrypted_content.restore(item, "encrypted_content", Value::Null);
                status.restore(item, "status", json!("completed"));
            }
            Self::Message {
                status,
                phase,
                part,
                split,
            } if item["type"] == "message" => {
                status.restore(item, "status", json!("completed"));
                phase.restore(item, "phase", Value::Null);
                let Some([one]) = item["content"].as_array().map(Vec::as_slice) else {
                    return;
                };
                if one["type"] != "output_text" {
                    return;
                }
                if let Some(part) = part {
                    let mut projected = Cow::Borrowed(one);
                    part.restore(&mut projected);
                    if let Cow::Owned(value) = projected {
                        item.to_mut()["content"][0] = value;
                    }
                } else if let Some(split) = split {
                    split.restore(item);
                }
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub(super) struct TextPart {
    annotations: Field,
    logprobs: Field,
}

impl TextPart {
    fn read(part: &Value) -> Option<Self> {
        (part["type"] == "output_text").then(|| Self {
            annotations: Field::read(part, "annotations", &json!([])),
            logprobs: Field::read(part, "logprobs", &json!([])),
        })
    }

    fn restore(self, part: &mut Cow<'_, Value>) {
        self.annotations.restore(part, "annotations", json!([]));
        self.logprobs.restore(part, "logprobs", json!([]));
    }
}

// The streaming adapter joins consecutive text parts. Require the reconstructed
// array to match the entire RPC array, including the exact UTF-8 boundaries.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub(super) struct Split {
    parts: Vec<(usize, TextPart)>,
    content: [u8; 32],
    kinds: Option<[u8; 32]>,
}

fn digest(value: &Value) -> [u8; 32] {
    let mut hash = Sha256::new();
    serde_json::to_writer(&mut hash, value).unwrap();
    hash.finalize().into()
}

impl Split {
    fn read(item: &Value, parts: &[Value]) -> Option<Self> {
        if !(2..=16).contains(&parts.len()) {
            return None;
        }
        let kinds = item[METADATA]
            .get("content_item_kinds")
            .filter(|v| v.as_array().is_some_and(|a| a.len() == parts.len()))
            .map(digest);
        let parts = parts
            .iter()
            .map(|p| {
                let shape = TextPart::read(p)?;
                if shape.annotations == Field::Other || shape.logprobs == Field::Other {
                    return None;
                }
                Some((p["text"].as_str()?.len(), shape))
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            parts,
            content: digest(&item["content"]),
            kinds,
        })
    }

    fn restore(&self, item: &mut Cow<'_, Value>) {
        let one = &item["content"][0];
        if !one.as_object().is_some_and(|o| {
            o.iter().all(|(k, v)| match k.as_str() {
                "type" | "text" => true,
                "annotations" | "logprobs" => {
                    v.is_null() || v.as_array().is_some_and(Vec::is_empty)
                }
                _ => false,
            })
        }) {
            return;
        }
        let Some(mut text) = one["text"].as_str() else {
            return;
        };
        let mut parts = Vec::with_capacity(self.parts.len());
        for &(len, shape) in &self.parts {
            let Some((piece, rest)) = text.split_at_checked(len) else {
                return;
            };
            text = rest;
            let mut part = Cow::Owned(json!({"type":"output_text","text":piece}));
            shape.restore(&mut part);
            parts.push(part.into_owned());
        }
        let content = Value::Array(parts);
        if !text.is_empty() || digest(&content) != self.content {
            return;
        }
        item.to_mut()["content"] = content;
        // Desktop can trim trailing unknown kinds to the merged part count.
        if let Some(expected) = self.kinds
            && let Some(kinds) = item[METADATA]["content_item_kinds"].as_array()
            && kinds.len() < self.parts.len()
        {
            let mut padded = kinds.clone();
            padded.resize(self.parts.len(), json!("unknown"));
            let candidate = Value::Array(padded);
            if digest(&candidate) == expected {
                item.to_mut()[METADATA]["content_item_kinds"] = candidate;
            }
        }
    }
}

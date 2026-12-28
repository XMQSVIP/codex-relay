//! Diagnostics only. Compare a projected HTTP item with an actual, identified
//! raw RPC event. Never use these truncated digests for history or authorization.
use super::{BLOCK, CompactionHint};
use serde::{Serialize, Serializer};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
};

const META: &str = "internal_chat_message_metadata_passthrough";
type Tag = [u8; 16];
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub(super) struct Observation {
    id: Tag,
    payload: Tag,
    metadata: Tag,
}
fn tag(hash: Sha256) -> Tag {
    hash.finalize()[..16].try_into().unwrap()
}
fn identity(item: &Value) -> Option<Tag> {
    let id = item["id"]
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 128)?;
    Some(tag(Sha256::new().chain_update(id)))
}

// Codex clears image detail on the model-facing Lite copy, after emitting the
// raw RPC event. Hash that projection without copying inline media. Never
// normalize the HTTP side: a detail still sent there is a real difference.
struct LiteParts<'a>(&'a [Value]);
impl Serialize for LiteParts<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        struct Part<'a>(&'a Value);
        impl Serialize for Part<'_> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                if self.0["type"] == "input_image"
                    && let Some(fields) = self.0.as_object()
                {
                    return serializer.collect_map(fields.iter().filter(|(k, _)| *k != "detail"));
                }
                self.0.serialize(serializer)
            }
        }
        serializer.collect_seq(self.0.iter().map(Part))
    }
}

impl Observation {
    pub(super) fn read(item: &Value) -> Option<Self> {
        Self::digest(item, false)
    }

    pub(super) fn from_rpc(item: &Value, lite: bool) -> Option<Self> {
        Self::digest(item, lite)
    }

    fn digest(item: &Value, lite: bool) -> Option<Self> {
        let id = identity(item)?;
        let mut payload = Sha256::new();
        let mut metadata = Sha256::new();
        for (k, v) in item.as_object()? {
            if lite
                && matches!(
                    (item["type"].as_str(), k.as_str()),
                    (
                        Some("function_call_output" | "custom_tool_call_output"),
                        "output"
                    ) | (Some("message"), "content")
                )
                && let Some(parts) = v.as_array()
            {
                serde_json::to_writer(&mut payload, &(k, LiteParts(parts))).ok()?;
                continue;
            }
            let hash = if k == META {
                &mut metadata
            } else {
                &mut payload
            };
            serde_json::to_writer(hash, &(k, v)).ok()?;
        }
        Some(Self {
            id,
            payload: tag(payload),
            metadata: tag(metadata),
        })
    }
}

impl CompactionHint {
    pub(crate) fn compare_events(&self, input: &[Cow<'_, Value>]) -> Value {
        // No positional guess for injections, missing IDs or repeated IDs. The
        // RPC echo is evidence of an item, not a capture of the model request.
        let mut known = HashMap::new();
        for (index, entry) in self.wire.observed.iter().enumerate() {
            known
                .entry(entry.id)
                .and_modify(|e| *e = None)
                .or_insert(Some((index, entry)));
        }
        let mut counts = HashMap::new();
        for id in input.iter().filter_map(|v| identity(v)) {
            *counts.entry(id).or_insert(0usize) += 1;
        }
        let mut checked = 0;
        let mut differences = 0;
        let mut by_kind = BTreeMap::new();
        let mut first = None;
        let mut last = None;
        let mut blocks = Vec::new();
        for (index, item) in input.iter().enumerate() {
            let Some(id) = identity(item) else { continue };
            if counts.get(&id) != Some(&1) {
                continue;
            }
            let Some(Some((position, prior))) = known.get(&id).copied() else {
                continue;
            };
            let Some(now) = Observation::read(item) else {
                continue;
            };
            checked += 1;
            let reason = if last.is_some_and(|last| position <= last) {
                Some("order")
            } else if prior.payload != now.payload {
                Some("payload")
            } else if prior.metadata != now.metadata {
                Some("metadata")
            } else {
                None
            };
            last = Some(position);
            if let Some(reason) = reason {
                differences += 1;
                let block = index / BLOCK;
                if blocks.len() < 8 && blocks.last() != Some(&block) {
                    blocks.push(block);
                }
                // Use only protocol constants as log keys, once per differing item.
                let kind = match item["type"].as_str() {
                    Some(
                        k @ ("message"
                        | "function_call"
                        | "function_call_output"
                        | "reasoning"
                        | "agent_message"
                        | "additional_tools"),
                    ) => k,
                    _ => "other",
                };
                let counts = by_kind.entry(kind).or_insert_with(BTreeMap::new);
                *counts.entry(reason).or_insert(0usize) += 1;
                first.get_or_insert_with(|| json!({"index":index,"kind":kind,"reason":reason}));
            }
        }
        json!({"observed":self.wire.observed.len(),"checked":checked,"unchecked":input.len().saturating_sub(1+checked),"different":differences,
            "firstDifference":first,"differentByKind":by_kind,"blockSize":BLOCK,"differentBlocks":blocks})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lite_normalizes_only_native_image_detail_for_diagnostics() {
        for (kind, field) in [
            ("function_call_output", "output"),
            ("custom_tool_call_output", "output"),
            ("message", "content"),
        ] {
            let raw = json!({"id":"item", "type":kind, (field):[
                {"type":"input_text","text":"label","detail":"keep"},
                {"type":"input_image","image_url":"data:image/jpeg;base64,YQ==","detail":"original"},
                {"type":"input_audio","audio_url":"data:audio/wav;base64,YQ=="},
                {"type":"input_image","image_url":"data:image/jpeg;base64,Yg==","detail":"high"}
            ]});
            let mut sent = raw.clone();
            for index in [1, 3] {
                sent[field][index].as_object_mut().unwrap().remove("detail");
            }
            let lite = Observation::from_rpc(&raw, true).unwrap();
            let regular = Observation::from_rpc(&raw, false).unwrap();
            assert_eq!(Observation::read(&sent).unwrap(), lite);
            assert_ne!(regular, lite);
            assert_eq!(Observation::read(&raw).unwrap(), regular);
            for (index, key) in [
                (0, "detail"),
                (1, "image_url"),
                (1, "detail"),
                (2, "audio_url"),
                (3, "image_url"),
            ] {
                let mut changed = sent.clone();
                changed[field][index][key] = json!("different");
                assert_ne!(Observation::read(&changed).unwrap().payload, lite.payload);
            }
            sent[field].as_array_mut().unwrap().swap(1, 3);
            assert_ne!(Observation::read(&sent).unwrap().payload, lite.payload);
        }
    }
}

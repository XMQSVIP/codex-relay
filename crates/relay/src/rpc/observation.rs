//! In-memory, diagnostic-only digests of identified response items. Never
//! used for matching, authorization, replay, or emitted as log values.
use serde::{Serialize, Serializer};
use serde_json::Value;
use sha2::{Digest, Sha256};

const META: &str = "internal_chat_message_metadata_passthrough";
type Tag = [u8; 16];
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub(crate) struct Observation {
    pub(crate) id: Tag,
    pub(crate) payload: Tag,
    pub(crate) metadata: Tag,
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

// The raw event precedes model preparation. Match only transformations
// known from this worker's catalog, never those of a later installation.
#[derive(Clone, Copy, Default)]
pub(crate) struct Projection {
    pub lite: bool,
    pub omit_metadata: bool,
}
impl From<&crate::native_catalog::ResponseDefaults> for Projection {
    fn from(defaults: &crate::native_catalog::ResponseDefaults) -> Self {
        Self {
            lite: defaults.use_responses_lite,
            omit_metadata: !defaults.openai_item_metadata,
        }
    }
}

impl Observation {
    pub(crate) fn read(item: &Value) -> Option<Self> {
        Self::from_rpc(item, Projection::default())
    }

    pub(crate) fn from_rpc(item: &Value, projection: Projection) -> Option<Self> {
        let id = identity(item)?;
        let mut payload = Sha256::new();
        let mut metadata = Sha256::new();
        for (k, v) in item.as_object()? {
            if k == META && projection.omit_metadata {
                continue;
            }
            if projection.lite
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn provider_metadata_filter_only_applies_to_the_native_echo() {
        let item = json!({"type":"message","id":"msg_x","role":"user","content":[]});
        let mut echo = item.clone();
        echo[META] = json!({"turn_id":"private"});
        let stripped = Projection::from(&crate::native_catalog::ResponseDefaults::default());
        let projected = Observation::from_rpc(&echo, stripped);
        assert_eq!(projected, Observation::read(&item));
        assert_ne!(projected, Observation::read(&echo));
    }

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
            let lite = Observation::from_rpc(
                &raw,
                Projection {
                    lite: true,
                    ..Default::default()
                },
            )
            .unwrap();
            let regular = Observation::from_rpc(&raw, Projection::default()).unwrap();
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

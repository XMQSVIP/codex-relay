//! Validate a direct Responses request while keeping large inline data in
//! its original wire buffer. Only the routing view can elide string contents.
use crate::{
    error::{Error, Result as RelayResult},
    responses::RequestLimit,
};
use axum::body::{Body, Bytes, HttpBody};
use futures_util::StreamExt;
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use std::fmt;

pub(super) enum Payload {
    // JSON requiring serialization. Admission already measures its size.
    Json(usize),
    // Validated original bytes and the reservation held during decoding.
    Wire(Bytes, RequestLimit),
    // Multipart, GET or DELETE.
    Other(Bytes),
}

impl Payload {
    pub(super) fn take(&mut self) -> Self {
        std::mem::replace(self, Self::Json(0))
    }
    pub(super) fn encode(self, value: &Value) -> RelayResult<Bytes> {
        match self {
            Self::Wire(bytes, _) | Self::Other(bytes) => Ok(bytes),
            Self::Json(size) => {
                let mut bytes = Vec::with_capacity(size);
                serde_json::to_writer(&mut bytes, value)?;
                Ok(bytes.into())
            }
        }
    }
    pub(super) async fn apply_client_effort(&mut self, value: &mut Value) -> RelayResult<()> {
        let input = value["input"].as_array().map_or(&[][..], Vec::as_slice);
        let reasoning = &value["reasoning"];
        let set_effort = reasoning["effort"] == "none"
            || ((reasoning.is_null() || reasoning.is_object())
                && reasoning["effort"].is_null()
                && !input
                    .iter()
                    .any(|item| item["type"] == "configuration_update"));
        let update_history = input.iter().any(crate::responses::none_effort_update);
        if !set_effort && !update_history {
            return Ok(());
        }
        let effort = crate::responses::DEFAULT_EFFORT;
        if let Self::Wire(bytes, _) = self
            && !update_history
            && value.get("reasoning").is_none()
        {
            // The validated top-level object contains at least model. Append a new
            // member without decoding large inline media or reformatting numbers.
            let end = bytes.iter().rposition(|&b| b == b'}').ok_or_else(invalid)?;
            let member = format!(r#","reasoning":{{"effort":"{effort}"}}"#);
            let mut wire = std::mem::take(bytes)
                .try_into_mut()
                .unwrap_or_else(|b| b.as_ref().into());
            wire.truncate(end);
            wire.extend_from_slice(member.as_bytes());
            wire.extend_from_slice(b"}");
            *bytes = wire.freeze();
        } else {
            self.materialize(value).await?;
        }
        if set_effort {
            value["reasoning"]["effort"] = effort.into();
        }
        if update_history && let Some(input) = value["input"].as_array_mut() {
            crate::responses::normalize_effort_updates(input);
        }
        Ok(())
    }
    // A late route change, WebSocket conversion or model mapping must never
    // hand the abbreviated routing view to another consumer.
    pub(super) async fn materialize(&mut self, value: &mut Value) -> RelayResult<()> {
        if let Self::Wire(bytes, limit) = self {
            let bytes = std::mem::take(bytes);
            let limit = limit.clone();
            *self = Self::Json(0);
            *value = Value::Null;
            *value = tokio::task::spawn_blocking(move || {
                let _reservation = limit;
                serde_json::from_slice(&bytes).map_err(|_| invalid())
            })
            .await
            .map_err(|_| invalid())??;
        }
        Ok(())
    }
}

// Known-length identity payloads use the same request policy on both sides
// of 32 MiB. Unknown lengths and compression still need the metered decoder.
pub(super) fn eligible(body: &Body, encoding: &str) -> bool {
    (encoding.trim().is_empty() || encoding.trim().eq_ignore_ascii_case("identity"))
        && body.size_hint().exact().is_some()
}

pub(super) async fn read(body: Body, limit: RequestLimit) -> RelayResult<(Payload, Value)> {
    let failed = || Error::new("INVALID_INPUT", "请求正文读取失败。");
    let expected = body.size_hint().exact().ok_or_else(failed)?;
    limit.check(expected)?;
    let expected = usize::try_from(expected).map_err(|_| failed())?;
    let mut stream = body.into_data_stream();
    let mut bytes = Vec::new();
    let mut whole = None;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| failed())?;
        if chunk.is_empty() {
            continue;
        }
        let size = bytes.len().checked_add(chunk.len()).ok_or_else(failed)?;
        limit.check(size as u64)?;
        if whole.is_some() || size > expected {
            return Err(failed());
        }
        if bytes.is_empty() && size == expected {
            whole = Some(chunk);
        } else {
            // Grow only with received data. A large Content-Length alone
            // cannot reserve a full upload or bypass the adaptive ledger.
            if size > bytes.capacity() {
                let target = expected.min(size.saturating_mul(2));
                bytes.try_reserve_exact(target - bytes.len()).map_err(|_| {
                    Error::new("REQUEST_MEMORY_PRESSURE", "当前可用内存不足以接收此请求。")
                })?;
            }
            bytes.extend_from_slice(&chunk);
        }
    }
    let bytes = whole.unwrap_or_else(|| Bytes::from(bytes));
    if bytes.len() != expected {
        return Err(failed());
    }
    tokio::task::spawn_blocking(move || inspect(bytes, limit))
        .await
        .map_err(|_| failed())?
}

fn inspect(bytes: Bytes, limit: RequestLimit) -> RelayResult<(Payload, Value)> {
    let mut decoder = serde_json::Deserializer::from_slice(&bytes);
    let view = Inspect(false).deserialize(&mut decoder);
    if let Ok(value) = view {
        decoder.end().map_err(|_| invalid())?;
        return Ok((Payload::Wire(bytes, limit), value));
    }
    // Duplicate fields must never be interpreted differently by the relay
    // and provider. Preserve the existing Value parser's last-key semantics.
    serde_json::from_slice(&bytes)
        .map(|value| (Payload::Json(0), value))
        .map_err(|_| invalid())
}

fn invalid() -> Error {
    Error::new("INVALID_INPUT", "请求 JSON 无效。")
}

// Only string payloads with no bearing on admission can be abbreviated.
// Never abbreviate IDs, models, encrypted history or tool declarations.
struct Inspect(bool);
impl<'de> DeserializeSeed<'de> for Inspect {
    type Value = Value;
    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        d.deserialize_any(self)
    }
}
impl<'de> Visitor<'de> for Inspect {
    type Value = Value;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }
    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_f64<E>(self, v: f64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        // Keep URL schemes intact so remote images still require direct execution.
        if self.0 && v.len() > 4096 {
            return Ok(Value::String(v.chars().take(16).collect()));
        }
        Ok(Value::String(v.to_owned()))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element_seed(Inspect(false))? {
            items.push(item);
        }
        Ok(Value::Array(items))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut object = serde_json::Map::new();
        while let Some(key) = map.next_key::<String>()? {
            let payload = matches!(
                key.as_str(),
                "image_url" | "audio_url" | "video_url" | "text" | "input" | "instructions"
            );
            let value = map.next_value_seed(Inspect(payload))?;
            if object.insert(key, value).is_some() {
                return Err(de::Error::custom("duplicate JSON key"));
            }
        }
        Ok(Value::Object(object))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::responses::RequestMemory;
    use serde_json::json;

    #[tokio::test]
    async fn routing_borrows_large_fields_but_rewrites_restore_the_entire_request() {
        let text = "大段正文\n".repeat(1600);
        let encrypted = "cipher".repeat(900);
        let value = json!({"model":"test-model","instructions":text,
            "input":[{"role":"user","content":[
                {"type":"input_text","text":text},
                {"type":"input_image","image_url":format!("https://example.org/{}", "a".repeat(8192))},
                {"type":"input_image","image_url":format!("data:image/png;base64,{}", "b".repeat(8192))}
            ]},{"type":"reasoning","encrypted_content":encrypted}]});
        let bytes = Bytes::from(serde_json::to_vec(&value).unwrap());
        let (payload, view) = read(Body::from(bytes.clone()), RequestMemory::default().begin(1))
            .await
            .unwrap();
        assert!(crate::media::json_size(&view).unwrap() < encrypted.len() + 1024);
        assert_eq!(view["input"][1]["encrypted_content"], encrypted);
        assert!(super::super::requirements::requires_direct(&view));
        let sent = payload.encode(&view).unwrap();
        assert_eq!(sent.as_ptr(), bytes.as_ptr());
        assert_eq!(sent, bytes);

        let (mut payload, mut view) = inspect(bytes, RequestMemory::default().begin(1)).unwrap();
        payload.materialize(&mut view).await.unwrap();
        assert_eq!(view, value);
        view["model"] = "mapped".into();
        let updated = payload.encode(&view).unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&updated).unwrap(), view);
    }

    #[tokio::test]
    async fn wire_reuse_above_32_mib_obeys_the_configured_request_limit() {
        let mut bytes = br#"{"model":"test-model", "input":""#.to_vec();
        bytes.resize(32 * 1024 * 1024 - 1, b'x');
        bytes.extend_from_slice(br#""}"#);
        let bytes = Bytes::from(bytes);
        let pool = RequestMemory::default();
        assert!(eligible(&Body::from(bytes.clone()), "identity"));
        assert!(
            matches!(read(Body::from(bytes.clone()),pool.begin(32)).await,Err(e) if e.code=="PAYLOAD_TOO_LARGE")
        );
        let (payload, view) = read(Body::from(bytes.clone()), pool.begin(33))
            .await
            .unwrap();
        assert_eq!(view["input"].as_str().unwrap().len(), 16);
        assert_eq!(payload.encode(&view).unwrap().as_ptr(), bytes.as_ptr());
    }

    #[tokio::test]
    async fn invalid_json_limits_and_duplicate_keys_cannot_bypass_validation() {
        let pool = RequestMemory::default();
        for bad in [
            b"{".as_slice(),
            br#"{"model":"x"}{}"#,
            b"{\"input\":\"\xff\"}",
        ] {
            assert!(
                matches!(inspect(Bytes::from_static(bad),pool.begin(1)),Err(e) if e.code=="INVALID_INPUT")
            );
        }
        let duplicate =
            Bytes::from_static(br#"{"model":"first","mo\u0064el":"last","input":{"a":1,"a":2}}"#);
        let (payload, value) = inspect(duplicate, pool.begin(1)).unwrap();
        assert!(matches!(payload, Payload::Json(_)));
        assert_eq!(value, json!({"model":"last","input":{"a":2}}));
        assert_eq!(payload.encode(&value).unwrap(), value.to_string());
        assert!(
            matches!(read(Body::from(vec![0;1024*1024+1]),pool.begin(1)).await,Err(e) if e.code=="PAYLOAD_TOO_LARGE")
        );
        assert!(!eligible(&Body::from("abc"), "gzip"));
        assert!(!eligible(
            &Body::from_stream(futures_util::stream::empty::<std::io::Result<Bytes>>()),
            ""
        ));
    }
}

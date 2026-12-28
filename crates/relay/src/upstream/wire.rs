//! Normalize responses from compatible providers before observing or bridging them.
use super::{dispatch, transport::Transfer};
use crate::error::{Error, Result};
use axum::http::header;
use bytes::Bytes;
use futures_util::{StreamExt, TryStreamExt, stream, stream::BoxStream};
use std::{collections::VecDeque, io::Read};

// Serialized by the same lock as the upstream socket. A continuation may
// branch from an older ID, so previous_response_id alone is not a turn fence.
#[derive(Default)]
pub(super) struct Turns {
    pub(super) discard: bool,
    current: Option<String>,
    finished: VecDeque<String>,
}

impl Turns {
    fn observe(&mut self, event: &serde_json::Value, terminal: bool) -> Result<bool> {
        let nested = event["response"]["id"].as_str();
        let direct = event["response_id"].as_str();
        let mismatch = || {
            Error::new(
                "UPSTREAM_INVALID_RESPONSE",
                "上游 WebSocket 响应标识不一致，请重新建立会话。",
            )
        };
        if nested.zip(direct).is_some_and(|(a, b)| a != b) {
            return Err(mismatch());
        }
        if let Some(id) = nested.or(direct).filter(|id| !id.is_empty()) {
            if self.finished.iter().any(|old| old == id) {
                return Ok(false);
            }
            match &self.current {
                Some(current) if current != id => return Err(mismatch()),
                None => self.current = Some(id.to_owned()),
                _ => {}
            }
        }
        if terminal && let Some(id) = self.current.take().filter(|id| id.len() <= 512) {
            if self.finished.len() == 32 {
                self.finished.pop_front();
            }
            self.finished.push_back(id);
        }
        Ok(true)
    }
}

pub(super) fn websocket_event(bytes: &[u8], turns: &mut Turns) -> Result<Option<(Bytes, bool)>> {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let event = dispatch::parse_document(bytes)?;
    let kind = event["type"]
        .as_str()
        .ok_or_else(|| Error::new("UPSTREAM_INVALID_RESPONSE", "上游 WebSocket 事件缺少类型。"))?;
    let terminal = dispatch::response_terminal(kind);
    if !turns.observe(&event, terminal)? {
        return Ok(None);
    }
    // Check the turn fence first. Delayed errors from a previous response
    // cannot close the current turn or invalidate the current socket.
    if matches!(kind, "error" | "response.failed") && super::connection_error(&event).is_some() {
        turns.discard = true;
    }
    let mut data = Vec::with_capacity(bytes.len() + 8);
    data.extend_from_slice(b"data: ");
    // Keep the common path byte-for-byte. Re-encode multiline messages as a
    // single data field so even line-oriented downstream clients can read them.
    if bytes.iter().any(|b| matches!(b, b'\r' | b'\n')) {
        serde_json::to_writer(&mut data, &event)?;
    } else {
        data.extend_from_slice(bytes);
    }
    data.extend_from_slice(b"\n\n");
    Ok(Some((Bytes::from(data), terminal)))
}

enum Encoding {
    Gzip,
    Zstd,
}

impl Encoding {
    fn decoder<'a>(self, input: impl Read + 'a) -> std::io::Result<Box<dyn Read + 'a>> {
        match self {
            Self::Gzip => Ok(Box::new(flate2::read::MultiGzDecoder::new(input))),
            Self::Zstd => {
                let mut decoder = zstd::stream::read::Decoder::new(input)?;
                decoder.window_log_max(26)?;
                Ok(Box::new(decoder))
            }
        }
    }
}

// Native account HTTP requests negotiate both encodings. Keep the API Key route's
// identity preference and its existing fallback for unexpected gzip.
pub(crate) fn native_http_chunks(
    response: reqwest::Response,
) -> Result<BoxStream<'static, Result<Bytes>>> {
    let invalid = || Error::new("UPSTREAM_INVALID_RESPONSE", "上游压缩响应编码无效。");
    let encoding = match crate::http_media::content_encoding(response.headers())
        .map_err(|_| invalid())?
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "" | "identity" => None,
        "gzip" => Some(Encoding::Gzip),
        "zstd" => Some(Encoding::Zstd),
        _ => return Err(invalid()),
    };
    let input = response.bytes_stream().map_err(super::http_error).boxed();
    Ok(match encoding {
        Some(encoding) => decompress(input, encoding),
        None => input,
    })
}

// Bound expansion independently of ordinary (uncompressed) Responses,
// including while the consumer is slow.
fn decompress(
    input: BoxStream<'static, Result<Bytes>>,
    encoding: Encoding,
) -> BoxStream<'static, Result<Bytes>> {
    use tokio_util::{
        io::{StreamReader, SyncIoBridge},
        sync::CancellationToken,
    };
    let cancel = CancellationToken::new();
    let guard = cancel.clone().drop_guard();
    let reader = SyncIoBridge::new(StreamReader::new(Box::pin(
        input
            .map_err(std::io::Error::other)
            .take_until(cancel.cancelled_owned()),
    )));
    let (tx, rx) = tokio::sync::mpsc::channel(2);
    tokio::task::spawn_blocking(move || {
        let invalid = || Error::new("UPSTREAM_INVALID_RESPONSE", "上游压缩响应无效。");
        let Ok(mut decoder) = encoding.decoder(reader) else {
            let _ = tx.blocking_send(Err(invalid()));
            return;
        };
        let mut buf = [0; 32 * 1024];
        let mut remaining = 64 * 1024 * 1024;
        loop {
            let result = match decoder.read(&mut buf) {
                Ok(0) => break,
                Ok(n) if n <= remaining => {
                    remaining -= n;
                    Ok(Bytes::copy_from_slice(&buf[..n]))
                }
                Ok(_) => Err(Error::new(
                    "PAYLOAD_TOO_LARGE",
                    "上游响应解压后超过 64 MiB。",
                )),
                Err(_) => Err(invalid()),
            };
            let failed = result.is_err();
            if tx.blocking_send(result).is_err() || failed {
                break;
            }
        }
    });
    Box::pin(stream::unfold((rx, guard), |(mut rx, guard)| async move {
        rx.recv().await.map(|data| (data, (rx, guard)))
    }))
}

pub(super) async fn normalize_response(transfer: &mut Transfer) -> Result<()> {
    if let Some(encoding) = transfer.headers.get(header::CONTENT_ENCODING) {
        if encoding.as_bytes().eq_ignore_ascii_case(b"gzip") {
            let input = std::mem::replace(&mut transfer.chunks, Box::pin(stream::empty()));
            transfer.chunks = decompress(input, Encoding::Gzip);
            transfer.headers.remove(header::CONTENT_ENCODING);
            transfer.headers.remove(header::CONTENT_LENGTH);
        } else if !encoding.as_bytes().eq_ignore_ascii_case(b"identity") {
            return Err(Error::new(
                "UPSTREAM_INVALID_RESPONSE",
                "不支持上游响应的压缩格式。",
            ));
        }
    }
    if transfer.headers.contains_key(header::CONTENT_TYPE) {
        return Ok(());
    }
    // Only infer SSE when no media type was supplied. Retain the exact chunks
    // and inspect a small prefix, including a BOM split across reads.
    let mut prefix = Vec::new();
    let mut chunks = Vec::new();
    while prefix.len() < 512 {
        let Some(chunk) = transfer.progress.wait(transfer.chunks.next()).await? else {
            break;
        };
        let chunk = chunk?;
        if chunk.is_empty() {
            continue;
        }
        prefix.extend_from_slice(&chunk[..chunk.len().min(512 - prefix.len())]);
        chunks.push(Ok(chunk));
        let initial = prefix
            .strip_prefix(b"\xef\xbb\xbf")
            .unwrap_or(&prefix)
            .trim_ascii_start();
        if initial.is_empty() || b"\xef\xbb\xbf".starts_with(initial) {
            continue;
        }
        let markers: [&[u8]; 5] = [b"data:", b"event:", b":", b"id:", b"retry:"];
        if markers.iter().any(|marker| initial.starts_with(marker)) {
            transfer
                .headers
                .insert(header::CONTENT_TYPE, "text/event-stream".parse().unwrap());
            break;
        }
        if !markers.iter().any(|marker| marker.starts_with(initial)) {
            break;
        }
    }
    let rest = std::mem::replace(&mut transfer.chunks, Box::pin(stream::empty()));
    transfer.chunks = Box::pin(stream::iter(chunks).chain(rest));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderMap, StatusCode};
    use futures_util::StreamExt;
    use std::io::Write;

    fn http(chunks: Vec<Bytes>) -> Transfer {
        Transfer {
            progress: crate::upstream::Progress::new(),
            retry_after: None,
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            chunks: Box::pin(stream::iter(chunks.into_iter().map(Ok))),
            link: None,
            model_started_at: None,
        }
    }

    #[test]
    fn only_a_current_connection_failure_discards_the_socket() {
        let mut turns = Turns::default();
        for (event, discard) in [
            (
                serde_json::json!({"type":"response.completed","response":{"id":"old"}}),
                false,
            ),
            (
                serde_json::json!({"type":"error","response_id":"old","error":{"code":"websocket_connection_limit_reached"}}),
                false,
            ),
            (
                serde_json::json!({"type":"response.failed","response":{"id":"new","error":{"code":"websocket_connection_limit_reached"}}}),
                true,
            ),
        ] {
            websocket_event(event.to_string().as_bytes(), &mut turns).unwrap();
            assert_eq!(turns.discard, discard);
        }
    }

    #[test]
    fn interleaved_ids_cannot_complete_the_wrong_turn() {
        let mut turns = Turns::default();
        let mut event =
            |value: serde_json::Value| websocket_event(value.to_string().as_bytes(), &mut turns);
        use serde_json::json;
        let done = |id: &str| json!({"type":"response.completed","response":{"id":id}});
        assert!(event(done("a")).unwrap().unwrap().1);
        assert!(event(done("a")).unwrap().is_none());
        assert!(
            !event(json!({"type":"response.created","response":{"id":"b"}}))
                .unwrap()
                .unwrap()
                .1
        );
        assert!(
            event(json!({"type":"error","response_id":"a"}))
                .unwrap()
                .is_none()
        );
        assert!(event(done("b")).unwrap().unwrap().1);
        assert!(event(done("a")).unwrap().is_none());
        event(json!({"type":"response.created","response":{"id":"c"}})).unwrap();
        assert_eq!(
            event(done("unexpected")).unwrap_err().code,
            "UPSTREAM_INVALID_RESPONSE"
        );
    }

    #[tokio::test]
    async fn split_sse_signature_and_gzip_body_preserve_bytes() {
        let text = "\u{feff}event: response.completed\r\ndata: {\"response\":{\"status\":\"completed\"}}\r\n\r\n";
        for compressed in [false, true] {
            let data = if compressed {
                let mut encoder =
                    flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
                encoder.write_all(text.as_bytes()).unwrap();
                encoder.finish().unwrap()
            } else {
                text.as_bytes().to_vec()
            };
            let mut transfer = http(
                data.into_iter()
                    .map(|byte| Bytes::from(vec![byte]))
                    .collect(),
            );
            if compressed {
                transfer
                    .headers
                    .insert(header::CONTENT_ENCODING, "gzip".parse().unwrap());
            }
            normalize_response(&mut transfer).await.unwrap();
            assert!(!transfer.headers.contains_key(header::CONTENT_ENCODING));
            assert_eq!(transfer.headers[header::CONTENT_TYPE], "text/event-stream");
            let mut wire = Vec::new();
            while let Some(chunk) = transfer.chunks.next().await {
                wire.extend_from_slice(&chunk.unwrap());
            }
            assert_eq!(wire, text.as_bytes());
            let events = dispatch::Events::responses().push(&wire).unwrap();
            assert_eq!(events[0]["type"], "response.completed");
        }
    }

    #[test]
    fn vendor_fields_and_bom_survive_and_invalid_frames_have_protocol_errors() {
        let frame = |depth: usize| {
            format!(
                "\u{feff}{{\"type\":\"response.completed\",\"response\":{{\"extension\":{}0{}}}}}",
                "[".repeat(depth),
                "]".repeat(depth)
            )
        };
        let (bytes, terminal) = websocket_event(frame(130).as_bytes(), &mut Turns::default())
            .unwrap()
            .unwrap();
        assert!(terminal);
        let mut events = dispatch::Events::responses().push(&bytes).unwrap();
        let value = events.pop().unwrap();
        assert!(value["response"]["extension"].is_array());
        for invalid in [frame(160).as_bytes(), b"broken", b"\xff"] {
            assert_eq!(
                websocket_event(invalid, &mut Turns::default())
                    .unwrap_err()
                    .code,
                "UPSTREAM_INVALID_RESPONSE"
            );
        }
        assert_eq!(
            dispatch::body_error(axum::Error::new(Error::new(
                "RESPONSE_CHAIN_MISMATCH",
                "fixture"
            )))
            .code,
            "RESPONSE_CHAIN_MISMATCH"
        );
    }
}

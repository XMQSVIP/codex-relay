//! Request decoding on the client side; model transport remains native.
use super::RequestLimit;
use crate::error::Error;
use axum::{
    extract::{FromRequest, Request},
    response::Response,
};
use serde_json::Value;
use std::io::Read;

#[derive(Clone)]
pub struct JsonBody(pub Value);
impl<S: Send + Sync> FromRequest<S> for JsonBody {
    type Rejection = Response;
    async fn from_request(mut request: Request, _state: &S) -> Result<Self, Self::Rejection> {
        let fail = crate::client_api::client_error;
        // Mixed-provider routing has already parsed and validated the HTTP envelope.
        if let Some(body) = request.extensions_mut().remove::<Self>() {
            return Ok(body);
        }
        let encoding = crate::http_media::content_encoding(request.headers())
            .map_err(fail)?
            .to_owned();
        let json = request
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(crate::http_media::is_json);
        if !json {
            return Err(fail(Error::new(
                "UNSUPPORTED_MEDIA_TYPE",
                "请求 Content-Type 必须是 application/json。",
            )));
        }
        let limit = RequestLimit::from_request(request.extensions());
        read_body(request.into_body(), &encoding, limit)
            .await
            .map(Self)
            .map_err(fail)
    }
}

/// Parse large and chunked requests as they arrive. Keep the fast slice parser
/// for small, known-length JSON and never retain compressed and expanded copies.
pub(crate) async fn read_body(
    body: axum::body::Body,
    encoding: &str,
    limit: RequestLimit,
) -> crate::error::Result<Value> {
    use axum::body::HttpBody;
    use futures_util::{StreamExt, TryStreamExt};
    use tokio_util::{
        io::{StreamReader, SyncIoBridge},
        sync::CancellationToken,
    };

    let encoding = encoding.trim().to_ascii_lowercase();
    let failed = || Error::new("INVALID_INPUT", "请求正文读取失败。");
    limit.check(body.size_hint().lower())?;
    if matches!(encoding.as_str(), "" | "identity")
        && body.size_hint().upper().is_some_and(|n| n <= 1024 * 1024)
    {
        let bytes = axum::body::to_bytes(body, usize::MAX)
            .await
            .map_err(|_| failed())?;
        limit.check(bytes.len() as u64)?;
        return tokio::task::spawn_blocking(move || {
            let _reservation = limit;
            serde_json::from_slice(&bytes)
                .map_err(|_| Error::new("INVALID_INPUT", "请求 JSON 无效。"))
        })
        .await
        .map_err(|_| failed())?;
    }
    // Dropping the request must also unblock a decoder waiting for the next chunk.
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    let stream = body
        .into_data_stream()
        .map_err(std::io::Error::other)
        .take_until(cancel.cancelled_owned());
    let input = SyncIoBridge::new(StreamReader::new(Box::pin(stream)));
    tokio::task::spawn_blocking(move || decode(input, &encoding, &limit))
        .await
        .map_err(|_| failed())?
}

pub(crate) fn decode_bounded(bytes: &[u8], encoding: &str) -> crate::error::Result<Value> {
    let encoding = encoding.trim().to_ascii_lowercase();
    if matches!(encoding.as_str(), "" | "identity") {
        return serde_json::from_slice(bytes)
            .map_err(|_| Error::new("INVALID_INPUT", "请求 JSON 无效。"));
    }
    let reader = decoder(bytes, &encoding)?;
    let mut decoded = Vec::new();
    reader
        .take(crate::media::BODY_LIMIT as u64 + 1)
        .read_to_end(&mut decoded)
        .map_err(|_| invalid_body())?;
    if decoded.len() > crate::media::BODY_LIMIT {
        return Err(Error::new("PAYLOAD_TOO_LARGE", "解压后的请求超过 32 MiB。"));
    }
    serde_json::from_slice(&decoded).map_err(|_| invalid_body())
}

fn invalid_body() -> Error {
    Error::new("INVALID_INPUT", "请求压缩内容或 JSON 无效。")
}

fn decoder<'a>(input: impl Read + 'a, encoding: &str) -> crate::error::Result<Box<dyn Read + 'a>> {
    let reader: Box<dyn Read + '_> = match encoding {
        "" | "identity" => Box::new(input),
        "gzip" => Box::new(flate2::read::MultiGzDecoder::new(input)),
        "zstd" => {
            let mut decoder =
                zstd::stream::read::Decoder::new(input).map_err(|_| invalid_body())?;
            decoder.window_log_max(27).map_err(|_| invalid_body())?;
            Box::new(decoder)
        }
        _ => {
            return Err(Error::new(
                "UNSUPPORTED_MEDIA_TYPE",
                "Content-Encoding 仅支持 identity、gzip 和 zstd。",
            ));
        }
    };
    Ok(reader)
}

// Count raw and expanded bytes independently. serde_json and the decompressor
// wrap I/O errors, so preserve the first policy failure for the client.
struct Meter<'a, R> {
    reader: R,
    size: u64,
    limit: &'a RequestLimit,
    rejected: &'a std::cell::Cell<Option<Error>>,
}

impl<R: Read> Read for Meter<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.reader.read(buf)?;
        self.size = self.size.saturating_add(n as u64);
        if let Err(error) = self.limit.check(self.size) {
            self.rejected.set(Some(error));
            return Err(std::io::Error::other("request body rejected"));
        }
        Ok(n)
    }
}

fn decode(input: impl Read, encoding: &str, limit: &RequestLimit) -> crate::error::Result<Value> {
    let rejected = std::cell::Cell::new(None);
    let wire = Meter {
        reader: input,
        size: 0,
        limit,
        rejected: &rejected,
    };
    let result = decoder(wire, encoding).and_then(|reader| {
        let expanded = Meter {
            reader,
            size: 0,
            limit,
            rejected: &rejected,
        };
        serde_json::from_reader(std::io::BufReader::with_capacity(64 * 1024, expanded))
            .map_err(|_| invalid_body())
    });
    if let Some(error) = rejected.take() {
        return Err(error);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    fn fixed() -> RequestLimit {
        crate::responses::RequestMemory::default().begin(128)
    }
    #[tokio::test]
    async fn streamed_json_handles_split_utf8_and_request_cancellation() {
        use axum::body::{Body, Bytes};
        let data = r#"{"input":"测试"}"#
            .as_bytes()
            .iter()
            .map(|b| Ok::<_, std::io::Error>(Bytes::copy_from_slice(&[*b])));
        let body = Body::from_stream(futures_util::stream::iter(data));
        assert_eq!(
            read_body(body, "identity", fixed()).await.unwrap()["input"],
            "测试"
        );

        let (tx, rx) = tokio::sync::mpsc::channel::<std::io::Result<Bytes>>(1);
        let body = Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx));
        let task = tokio::spawn(read_body(body, "", fixed()));
        tx.send(Ok(Bytes::from_static(b"{"))).await.unwrap();
        let permit = tx.reserve().await.unwrap();
        drop(permit);
        task.abort();
        tokio::time::timeout(std::time::Duration::from_secs(2), tx.closed())
            .await
            .unwrap();
    }

    #[test]
    fn compressed_and_plain_requests_accept_large_payloads() {
        let body = br#"{"model":"m","input":"hello"}"#;
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(body).unwrap();
        for (data, encoding) in [
            (body.to_vec(), "identity"),
            (gz.finish().unwrap(), "gzip"),
            (zstd::stream::encode_all(&body[..], 1).unwrap(), "zstd"),
        ] {
            assert_eq!(
                decode(&data[..], encoding, &fixed()).unwrap()["input"],
                "hello"
            );
        }
        let mut large = vec![b' '; crate::media::BODY_LIMIT + 1];
        large.extend_from_slice(body);
        let compressed = zstd::stream::encode_all(&large[..], 1).unwrap();
        assert_eq!(
            decode_bounded(&compressed, "zstd").unwrap_err().code,
            "PAYLOAD_TOO_LARGE"
        );
        assert_eq!(
            decode(&compressed[..], "zstd", &fixed()).unwrap()["input"],
            "hello"
        );
        assert_eq!(
            decode(&large[..], "identity", &fixed()).unwrap()["input"],
            "hello"
        );
        assert!(decode(&b"broken"[..], "gzip", &fixed()).is_err());
        assert_eq!(
            decode(&body[..], "br", &fixed()).unwrap_err().code,
            "UNSUPPORTED_MEDIA_TYPE"
        );
    }
}

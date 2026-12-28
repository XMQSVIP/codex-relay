//! Optional ingress body capture. Never collects authentication headers.
use crate::{admin::AdminState, operations::Operations};
use axum::{
    body::{Body, Bytes},
    extract::{Request, State},
    middleware::Next,
    response::Response,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{Stream, StreamExt};
use serde_json::{Value, json};
use std::{
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};
use uuid::Uuid;

const LIMIT: usize = 32 * 1024 * 1024;

const CHUNK: usize = 256 * 1024;

#[derive(Default)]
struct Content {
    chunks: Vec<Bytes>,
    tail: Vec<u8>,
    len: usize,
    truncated: bool,
    complete: bool,
}
impl Content {
    fn append(&mut self, bytes: &[u8]) {
        let take = bytes.len().min(LIMIT - self.len);
        self.truncated |= take < bytes.len();
        self.len += take;
        let mut remaining = &bytes[..take];
        while !remaining.is_empty() {
            if self.tail.len() == CHUNK {
                self.chunks.push(std::mem::take(&mut self.tail).into());
            }
            let n = remaining.len().min(CHUNK - self.tail.len());
            self.tail.extend_from_slice(&remaining[..n]);
            remaining = &remaining[n..];
        }
    }
    fn frame(&mut self, value: &Value) {
        if self.truncated {
            return;
        }
        if serde_json::to_writer(&mut *self, value).is_err() {
            self.truncated = true;
            return;
        }
        self.append(b"\n");
    }

    fn into_record(mut self, epoch: u64, response: Option<(&str, Option<u16>)>) -> Record {
        let mut meta = json!({"debug":true,"debugRevision":epoch,"textOmitted":false,"truncated":self.truncated,"complete":self.complete});
        if let Some((transport, status)) = response {
            meta["transport"] = json!(transport);
            meta["statusCode"] = json!(status);
        }
        if !self.tail.is_empty() {
            self.chunks.push(self.tail.into());
        }
        Record {
            meta: meta.to_string(),
            chunks: self.chunks,
            len: self.len,
        }
    }
}

pub(crate) struct Record {
    pub(crate) meta: String,
    pub(crate) chunks: Vec<Bytes>,
    pub(crate) len: usize,
}

pub(crate) fn attach_body(value: &mut Value, bytes: Vec<u8>) {
    let (text, encoding) = match String::from_utf8(bytes) {
        Ok(text) => (text, "utf8"),
        Err(error) => (STANDARD.encode(error.as_bytes()), "base64"),
    };
    value["encoding"] = json!(encoding);
    value["body"] = Value::String(text);
}

// Stop serializing WebSocket frames at the same byte boundary as HTTP capture.
impl std::io::Write for Content {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let before = self.len;
        self.append(bytes);
        Ok(self.len - before)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// Pin the opt-in revision on receipt. Only retain the wire buffer if the
// lane can start now: queued requests already own their parsed input.
pub(crate) struct WebSocketRequest {
    epoch: u64,
    wire: Option<Bytes>,
}

impl WebSocketRequest {
    pub(crate) fn received(ops: &Operations, bytes: Bytes, immediate: bool) -> Option<Self> {
        let epoch = ops.debug_epoch()?;
        let wire = (immediate
            && (CHUNK..LIMIT).contains(&bytes.len())
            && !bytes.contains(&b'\n')
            && !bytes.contains(&b'\r'))
        .then_some(bytes);
        Some(Self { epoch, wire })
    }

    pub(crate) fn start(self, ops: Arc<Operations>, id: Uuid, frame: &Value) -> Option<Capture> {
        if ops.debug_epoch() != Some(self.epoch) {
            return None;
        }
        let mut capture = Capture::with_epoch(ops, id, "websocket", self.epoch);
        if let Some(bytes) = self.wire {
            capture.request.len = bytes.len();
            capture.request.chunks.push(bytes);
            capture.request.append(b"\n");
            capture.request.complete = true;
        } else {
            capture.request_frame(frame);
        }
        Some(capture)
    }
}

pub(crate) struct Capture {
    ops: Arc<Operations>,
    id: Uuid,
    epoch: u64,
    request: Content,
    response: Content,
    transport: String,
    status: Option<u16>,
}
impl Capture {
    pub(crate) fn new(ops: Arc<Operations>, id: Uuid, transport: &str) -> Option<Self> {
        let epoch = ops.debug_epoch()?;
        Some(Self::with_epoch(ops, id, transport, epoch))
    }

    fn with_epoch(ops: Arc<Operations>, id: Uuid, transport: &str, epoch: u64) -> Self {
        Self {
            ops,
            id,
            epoch,
            request: Content::default(),
            response: Content::default(),
            transport: transport.into(),
            status: None,
        }
    }
    fn enabled(&mut self) -> bool {
        if self.ops.debug_epoch() == Some(self.epoch) {
            return true;
        }
        self.request = Content::default();
        self.response = Content::default();
        false
    }
    pub(crate) fn request_frame(&mut self, value: &Value) {
        if self.enabled() {
            self.request.frame(value);
            self.request.complete = true;
        }
    }
    pub(crate) fn response_frame(&mut self, value: &Value) {
        if self.enabled() {
            self.response.frame(value);
        }
    }
    pub(crate) fn complete(&mut self) {
        self.response.complete = true;
    }
    fn save(&mut self) {
        if !self.enabled() {
            return;
        }
        let request = std::mem::take(&mut self.request).into_record(self.epoch, None);
        let response = std::mem::take(&mut self.response)
            .into_record(self.epoch, Some((&self.transport, self.status)));
        self.ops
            .save_debug_content(self.id, self.epoch, &request, &response);
    }
}
impl Drop for Capture {
    fn drop(&mut self) {
        self.save();
    }
}

struct CapturedBody {
    stream: Pin<Box<dyn Stream<Item = Result<Bytes, axum::Error>> + Send>>,
    capture: Arc<Mutex<Capture>>,
    response: bool,
}
impl Stream for CapturedBody {
    type Item = Result<Bytes, axum::Error>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let result = self.stream.as_mut().poll_next(cx);
        let mut capture = self.capture.lock().unwrap();
        if !capture.enabled() {
            return result;
        }
        let content = if self.response {
            &mut capture.response
        } else {
            &mut capture.request
        };
        match &result {
            Poll::Ready(Some(Ok(bytes))) => content.append(bytes),
            Poll::Ready(None) => content.complete = true,
            _ => {}
        }
        result
    }
}
fn wrap(body: Body, capture: Arc<Mutex<Capture>>, response: bool) -> Body {
    Body::from_stream(CapturedBody {
        stream: body.into_data_stream().boxed(),
        capture,
        response,
    })
}
pub(crate) async fn middleware(
    State(state): State<Arc<AdminState>>,
    request: Request,
    next: Next,
) -> Response {
    if request.method() != axum::http::Method::POST
        || crate::profiles::cloud::endpoint(request.uri().path())
    {
        return next.run(request).await;
    }
    let Some(context) = request
        .extensions()
        .get::<crate::execution::RequestContext>()
    else {
        return next.run(request).await;
    };
    let Some(capture) = Capture::new(state.operations.clone(), context.id, "http") else {
        return next.run(request).await;
    };
    let capture = Arc::new(Mutex::new(capture));
    let (parts, body) = request.into_parts();
    let response = next
        .run(Request::from_parts(
            parts,
            wrap(body, capture.clone(), false),
        ))
        .await;
    {
        let mut saved = capture.lock().unwrap();
        saved.status = Some(response.status().as_u16());
        if response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| crate::http_media::is_type(value, "text/event-stream"))
        {
            saved.transport = "sse".into();
        }
    }
    let (parts, body) = response.into_parts();
    Response::from_parts(parts, wrap(body, capture, true))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (tempfile::TempDir, Arc<Operations>, Uuid) {
        let dir = tempfile::tempdir().unwrap();
        let ops = Operations::open(dir.path()).unwrap();
        let id = Uuid::new_v4();
        rusqlite::Connection::open(dir.path().join("operations.sqlite3")).unwrap().execute(
            "INSERT INTO requests(id,started_at,kind,action,status) VALUES(?1,?2,'inference','responses','succeeded')",
            rusqlite::params![id.to_string(),crate::now_ms() as i64],
        ).unwrap();
        (dir, ops, id)
    }
    #[tokio::test]
    async fn streamed_bytes_are_unchanged_and_success_content_is_saved() {
        let (_dir, ops, id) = fixture();
        ops.set_debug(true, 0).unwrap();
        let capture = Arc::new(Mutex::new(Capture::new(ops.clone(), id, "sse").unwrap()));
        let request = b"{ \"input\":\"private prompt\",\"reasoning\":{\"effort\":\"high\"} }";
        let bytes = axum::body::to_bytes(
            wrap(Body::from(request.as_slice()), capture.clone(), false),
            LIMIT,
        )
        .await
        .unwrap();
        assert_eq!(bytes.as_ref(), request);
        let response = "data: {\"delta\":\"hello\"}\n\ndata: [DONE]\n\n";
        let body = Body::from_stream(futures_util::stream::iter([
            Ok::<_, std::io::Error>(Bytes::from_static(b"data: {\"delta\":\"hello\"}\n\n")),
            Ok(Bytes::from_static(b"data: [DONE]\n\n")),
        ]));
        let output = axum::body::to_bytes(wrap(body, capture.clone(), true), LIMIT)
            .await
            .unwrap();
        assert_eq!(output.as_ref(), response.as_bytes());
        drop(capture);
        let saved = ops.request_content(id).unwrap();
        assert_eq!(
            saved["request"]["body"],
            std::str::from_utf8(request).unwrap()
        );
        assert_eq!(saved["response"]["body"], response);
        assert_eq!(saved["response"]["complete"], true);
    }
    #[test]
    fn disable_clears_raw_content_and_old_captures_cannot_repopulate_after_reenable() {
        let (_dir, ops, id) = fixture();
        assert!(Capture::new(ops.clone(), id, "http").is_none());
        ops.set_debug(true, 0).unwrap();
        let mut old = Capture::new(ops.clone(), id, "websocket").unwrap();
        old.request_frame(&json!({"input":"private"}));
        old.response_frame(&json!({"delta":"partial"}));
        old.save();
        assert_eq!(
            ops.request_content(id).unwrap()["response"]["complete"],
            false
        );
        assert!(ops.set_debug(false, 0).is_err());
        old.request_frame(&json!({"input":"pending"}));
        assert!(old.request.tail.capacity() > 0);
        ops.set_debug(false, 1).unwrap();
        old.response_frame(&json!({"delta":"discarded"}));
        assert_eq!(old.request.tail.capacity(), 0);
        assert_eq!(old.response.tail.capacity(), 0);
        assert!(ops.request_content(id).unwrap()["request"].is_null());
        ops.set_debug(true, 2).unwrap();
        drop(old);
        assert!(ops.request_content(id).unwrap()["response"].is_null());
    }
    #[tokio::test]
    async fn partial_stream_is_delivered_immediately_and_saved_on_drop() {
        let (_dir, ops, id) = fixture();
        ops.set_debug(true, 0).unwrap();
        let capture = Arc::new(Mutex::new(Capture::new(ops.clone(), id, "sse").unwrap()));
        let stream = futures_util::stream::once(async {
            Ok::<_, std::io::Error>(Bytes::from_static(b"data: partial\n\n"))
        })
        .chain(futures_util::stream::pending());
        let mut output = wrap(Body::from_stream(stream), capture, true).into_data_stream();
        let first = tokio::time::timeout(std::time::Duration::from_secs(1), output.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(first.as_ref(), b"data: partial\n\n");
        drop(output);
        let saved = ops.request_content(id).unwrap();
        assert_eq!(saved["response"]["body"], "data: partial\n\n");
        assert_eq!(saved["response"]["complete"], false);
    }
    #[test]
    fn restart_disables_capture_and_removes_saved_raw_content() {
        let (dir, ops, id) = fixture();
        ops.set_debug(true, 0).unwrap();
        let mut capture = Capture::new(ops.clone(), id, "http").unwrap();
        capture.request_frame(&json!({"input":"private"}));
        drop(capture);
        drop(ops);
        let reopened = Operations::open(dir.path()).unwrap();
        assert_eq!(reopened.debug_settings()["enabled"], false);
        assert!(reopened.request_content(id).unwrap()["request"].is_null());
    }
    #[test]
    fn websocket_reuses_immediate_single_lines_without_retaining_waiting_frames() {
        let (_dir, ops, id) = fixture();
        let frame = json!({"type":"response.create","input":"x".repeat(CHUNK)});
        let bytes = Bytes::from(serde_json::to_vec(&frame).unwrap());
        assert!(WebSocketRequest::received(&ops, bytes.clone(), true).is_none());
        ops.set_debug(true, 0).unwrap();
        let immediate = WebSocketRequest::received(&ops, bytes.clone(), true).unwrap();
        let capture = immediate.start(ops.clone(), id, &frame).unwrap();
        assert_eq!(capture.request.chunks[0].as_ptr(), bytes.as_ptr());
        drop(capture);
        let saved = ops.request_content(id).unwrap();
        assert_eq!(saved["request"]["body"], format!("{frame}\n"));

        let waiting = WebSocketRequest::received(&ops, bytes, false).unwrap();
        assert!(waiting.wire.is_none());
        let multiline = Bytes::from(format!("{}\n", frame));
        assert!(
            WebSocketRequest::received(&ops, multiline, true)
                .unwrap()
                .wire
                .is_none()
        );
        ops.set_debug(false, 1).unwrap();
        ops.set_debug(true, 2).unwrap();
        assert!(waiting.start(ops.clone(), id, &frame).is_none());
        assert!(ops.request_content(id).unwrap()["request"].is_null());
    }

    #[test]
    fn segmented_debug_records_roundtrip_binary_and_utf8_across_chunk_boundaries() {
        let (_dir, ops, id) = fixture();
        ops.set_debug(true, 0).unwrap();
        let mut capture = Capture::new(ops.clone(), id, "http").unwrap();
        let mut input = "a".repeat(CHUNK - 1);
        input.push_str("界\n\n\"\\");
        let mut output = vec![0xff; CHUNK * 2 + 1];
        output.extend_from_slice(b"\0\n");
        capture.request.append(input.as_bytes());
        capture.request.complete = true;
        capture.response.append(&output);
        capture.complete();
        capture.status = Some(200);
        drop(capture);
        let content = ops.request_content(id).unwrap();
        assert_eq!(content["request"]["body"], input);
        assert_eq!(content["request"]["encoding"], "utf8");
        assert_eq!(content["response"]["encoding"], "base64");
        assert_eq!(content["response"]["statusCode"], 200);
        assert_eq!(
            STANDARD
                .decode(content["response"]["body"].as_str().unwrap())
                .unwrap(),
            output
        );
        ops.clear_request_history().unwrap();
        assert!(ops.request_content(id).is_err());
    }

    #[test]
    fn binary_is_lossless_and_oversized_content_is_marked() {
        let mut content = Content::default();
        content.append(&[0xff, 0, 0x80]);
        let mut value = json!({});
        attach_body(&mut value, content.tail);
        assert_eq!(value["encoding"], "base64");
        assert_eq!(
            STANDARD.decode(value["body"].as_str().unwrap()).unwrap(),
            [0xff, 0, 0x80]
        );
        let mut content = Content::default();
        content.frame(&json!({"text":"hello\n"}));
        assert_eq!(content.tail, b"{\"text\":\"hello\\n\"}\n");
        let padding = vec![b'x'; CHUNK];
        while content.len < LIMIT - 4 {
            content.append(&padding[..CHUNK.min(LIMIT - 4 - content.len)]);
        }
        content.frame(&json!("abcdef"));
        assert_eq!(&content.tail[CHUNK - 4..], b"\"abc");
        assert_eq!(content.len, LIMIT);
        assert!(content.truncated);
    }
}

use axum::{
    Json, Router,
    body::{Body, Bytes, to_bytes},
    extract::{
        Request, State,
        ws::{Message, WebSocketUpgrade},
    },
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use codex_relay::{
    admin::{AdminState, router},
    operations::{ApiKeyCreate, DEFAULT_GROUP, StatsQuery},
};
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tower::ServiceExt;

#[path = "api_key_upstreams/accounts.rs"]
mod accounts;
#[path = "api_key_upstreams/delivery.rs"]
mod delivery;
#[path = "api_key_upstreams/history.rs"]
mod history;
#[path = "api_key_upstreams/http.rs"]
mod http;
#[path = "api_key_upstreams/model_mapping.rs"]
mod model_mapping;
#[path = "api_key_upstreams/model_trace.rs"]
mod model_trace;
#[path = "api_key_upstreams/search.rs"]
mod search;
#[path = "api_key_upstreams/service_tier.rs"]
mod service_tier;
#[path = "api_key_upstreams/streaming.rs"]
mod streaming;
#[path = "api_key_upstreams/websocket.rs"]
mod websocket;

#[derive(Default)]
struct Upstream {
    calls: Mutex<Vec<(String, String, Bytes)>>,
    retrievals: Mutex<Vec<Retrieval>>,
    response_tier: Mutex<Value>,
    response_content_type: Mutex<Option<String>>,
    image_barrier: Mutex<Option<Arc<tokio::sync::Barrier>>>,
    event_override: Mutex<Option<String>>,
    events: Mutex<Option<tokio::sync::mpsc::Receiver<Value>>>,
    response_override: Mutex<Option<String>>,
    limit_lookups: AtomicBool,
    sse_layout: Mutex<Option<(String, String)>>,
    sse_keep_open: AtomicBool,
    cut_after_terminal: AtomicBool,
    sse_status: Mutex<Option<String>>,
    ws_handshake: Mutex<Option<Arc<HandshakeGate>>>,
    http_headers: Mutex<Option<Arc<HandshakeGate>>>,
    sockets: AtomicUsize,
    closed_sockets: AtomicUsize,
    idle_pong: tokio::sync::Notify,
    ids: AtomicUsize,
    ws_status: AtomicUsize,
}
#[derive(Default)]
struct HandshakeGate {
    entered: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}
struct Retrieval {
    method: Method,
    target: String,
    headers: HeaderMap,
}
fn with_response_tier(state: &Upstream, mut response: Value) -> Value {
    let tier = state.response_tier.lock().unwrap().clone();
    if !tier.is_null() {
        response["service_tier"] = tier;
    }
    response
}
fn automatic_compaction_output(request: &Value, id: &str) -> Value {
    if request["input"] == "plain-history-fixture" {
        json!([{"type":"message","id":format!("msg_{id}"),"role":"assistant","content":[{"type":"output_text","text":"plain answer"}]}])
    } else if request["context_management"].is_array() {
        // This fixture tests transport preservation, not a provider's tokenizer
        // or decision to compact. Unknown fields must survive as well.
        json!([{"type":"compaction","id":format!("cmp_{id}"),
            "encrypted_content":format!("synthetic-opaque-{id}"),"vendor_compaction":{"kept":true}}])
    } else {
        json!([])
    }
}
async fn http(State(state): State<Arc<Upstream>>, request: Request) -> Response {
    let path = request.uri().path().to_owned();
    let stream_retrieval = request.method() == Method::GET
        && request
            .uri()
            .query()
            .is_some_and(|query| query.split('&').any(|pair| pair == "stream=true"))
        && request
            .headers()
            .get("accept")
            .is_some_and(|v| v == "text/event-stream");
    if matches!(*request.method(), Method::GET | Method::DELETE)
        && path.starts_with("/prefix/v1/responses/")
    {
        if state.limit_lookups.load(Ordering::SeqCst) {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                [("retry-after", "10")],
                Json(json!({"error":{"code":"rate_limit_exceeded"}})),
            )
                .into_response();
        }
        state.retrievals.lock().unwrap().push(Retrieval {
            method: request.method().clone(),
            target: request.uri().path_and_query().unwrap().to_string(),
            headers: request.headers().clone(),
        });
    }
    let auth = request
        .headers()
        .get("authorization")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(request.headers().get("cookie").is_none());
    if path.ends_with("/alpha/search") {
        assert_eq!(request.headers().get_all("content-type").iter().count(), 1);
        // Standalone search shares its handler, not the native Codex client.
        for key in [
            "originator",
            "x-codex-turn-metadata",
            "version",
            "accept-encoding",
        ] {
            assert!(!request.headers().contains_key(key));
        }
    }
    let bytes = to_bytes(request.into_body(), 32 * 1024 * 1024)
        .await
        .unwrap();
    state
        .calls
        .lock()
        .unwrap()
        .push((path.clone(), auth, bytes.clone()));
    if path.ends_with("/models") {
        if path.contains("/no-models/") {
            return StatusCode::NOT_FOUND.into_response();
        }
        return Json(json!({"data":[{"id":"test-model"}]})).into_response();
    }
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let headers = state.http_headers.lock().unwrap().clone();
    if let Some(gate) = headers {
        gate.entered.notify_one();
        gate.resume.notified().await;
    }
    let barrier = state.image_barrier.lock().unwrap().clone();
    if let Some(barrier) = barrier {
        assert_eq!(value["input"][0]["content"].as_array().unwrap().len(), 10);
        barrier.wait().await;
    }
    if let Some(code) = value["model"]
        .as_str()
        .and_then(|s| s.strip_prefix("error-"))
        .and_then(|s| s.parse::<u16>().ok())
    {
        return (
            StatusCode::from_u16(code).unwrap(),
            [("retry-after", "7")],
            Json(json!({"error":{"code":"upstream_exact","message":"original error"}})),
        )
            .into_response();
    }
    if path.ends_with("/alpha/search") {
        if let Some(mode @ ("usage" | "usage-error" | "usage-invalid")) =
            value["commands"]["test_mode"].as_str()
        {
            let usage = json!({"input_tokens":12,"output_tokens":4,"input_tokens_details":{"cached_tokens":3}});
            return match mode {
                "usage-error" => (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"code":"bad_search"},"usage":usage})),
                )
                    .into_response(),
                "usage-invalid" => Json(json!({"usage":usage})).into_response(),
                _ => Json(json!({"output":"search result","usage":usage})).into_response(),
            };
        }
        if value["commands"]["test_mode"] == "malformed" {
            return (StatusCode::OK, "not json").into_response();
        }
        if value["commands"]["test_mode"] == "slow" {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        }
        return Json(json!({"output":"search result","encrypted_output":"OPAQUE_SEARCH","results":[{"ref_id":"turn0search0","url":"https://example.com","future_field":true}],"unknown":{"kept":true}})).into_response();
    }
    if let Some(events) = state.events.lock().unwrap().take() {
        use futures_util::StreamExt;
        let frames = tokio_stream::wrappers::ReceiverStream::new(events)
            .map(|v| Ok::<_, std::convert::Infallible>(format!("data: {v}\n\n")));
        return (
            [("content-type", "text/event-stream")],
            Body::from_stream(frames),
        )
            .into_response();
    }
    if let Some(body) = state.event_override.lock().unwrap().clone() {
        let status = if value["model"] == "sse-503" {
            StatusCode::SERVICE_UNAVAILABLE
        } else {
            StatusCode::OK
        };
        let body = if state.sse_keep_open.load(Ordering::SeqCst) {
            open_event_stream(body)
        } else {
            Body::from(body)
        };
        return (status, [("content-type", "text/event-stream")], body).into_response();
    }
    if let Some(body) = state.response_override.lock().unwrap().clone() {
        return ([("content-type", "application/json")], body).into_response();
    }
    let id = format!("resp_{}", state.ids.fetch_add(1, Ordering::SeqCst));
    let mut response = with_response_tier(
        &state,
        json!({"id":id,"object":"response","status":"completed","model":"test-model","output":automatic_compaction_output(&value,&id),"usage":{"input_tokens":4,"output_tokens":2,"total_tokens":6},"upstream_extension":{"kept":true}}),
    );
    if let Some(status) = state.sse_status.lock().unwrap().as_ref() {
        response["status"] = json!(status);
    }
    if value["input"] == "latency-fixture" {
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    }
    if value["stream"] == true || stream_retrieval {
        let compact = response["output"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                format!(
                    "data: {}\n\n",
                    json!({"type":"response.output_item.done","output_index":0,"item":item})
                )
            })
            .collect::<String>();
        let content_type = state
            .response_content_type
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| "text/event-stream".into());
        let mut body = format!(
            "event: vendor.extension\ndata: {{\"type\":\"vendor.extension\",\"extra\":7}}\n\n{compact}data: {{\"type\":\"response.output_text.delta\",\"delta\":\"OK\"}}\n\ndata: {}\n\n",
            json!({"type":format!("response.{}", response["status"].as_str().unwrap()),"response":response})
        );
        if let Some((line, blank)) = state.sse_layout.lock().unwrap().as_ref() {
            body = format!(
                "\u{feff}{}",
                body.split("\n\n")
                    .filter(|frame| !frame.is_empty())
                    .map(|frame| {
                        format!(
                            "{}{line}: comment{blank}{blank}",
                            frame.split('\n').collect::<Vec<_>>().join(line)
                        )
                    })
                    .collect::<String>()
            );
        }
        let body = if state.cut_after_terminal.load(Ordering::SeqCst) {
            use futures_util::StreamExt;
            Body::from_stream(
                futures_util::stream::once(async move { Ok(Bytes::from(body)) }).chain(
                    futures_util::stream::once(async {
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        Err(std::io::Error::other("after completion"))
                    }),
                ),
            )
        } else if state.sse_keep_open.load(Ordering::SeqCst) {
            open_event_stream(body)
        } else {
            Body::from(body)
        };
        return (
            [
                ("content-type", content_type.as_str()),
                ("x-upstream-extension", "yes"),
            ],
            body,
        )
            .into_response();
    }
    Json(if path.contains("/images/"){json!({"data":[{"b64_json":"aGVsbG8="}],"vendor":true})}else if path.ends_with("/compact"){with_response_tier(&state,json!({"object":"response.compaction","output":[{"type":"compaction","encrypted_content":"opaque"}]}))}else{response}).into_response()
}
fn open_event_stream(body: String) -> Body {
    use futures_util::StreamExt;
    Body::from_stream(
        futures_util::stream::once(
            async move { Ok::<_, std::convert::Infallible>(Bytes::from(body)) },
        )
        .chain(futures_util::stream::pending()),
    )
}

async fn websocket(State(state): State<Arc<Upstream>>, ws: WebSocketUpgrade) -> Response {
    let gate = state.ws_handshake.lock().unwrap().clone();
    if let Some(gate) = gate {
        gate.entered.notify_one();
        gate.resume.notified().await;
    }
    let status = state.ws_status.load(Ordering::SeqCst);
    if status != 0 {
        return StatusCode::from_u16(status as u16).unwrap().into_response();
    }
    state.sockets.fetch_add(1, Ordering::SeqCst);
    ws.on_upgrade(move|mut socket|async move {
        let mut late = None;
        while let Some(Ok(Message::Text(text)))=socket.recv().await {
            let value:Value=serde_json::from_str(&text).unwrap();
            assert_eq!(value["type"],"response.create");assert!(value.get("stream").is_none());
            state.calls.lock().unwrap().push(("ws".into(),"Bearer upstream-test-secret".into(),Bytes::from(text.to_string())));
            let events = state.events.lock().unwrap().take();
            if let Some(mut events) = events {
                while let Some(event) = events.recv().await {
                    if socket.send(Message::Text(event.to_string().into())).await.is_err() {return;}
                }
                continue;
            }
            if value["model"]=="disconnect" {break;}
            if matches!(value["input"].as_str(), Some("websocket_connection_limit_reached" | "previous_response_not_found")) {
                let error=json!({"type":"error","status_code":429,"error":{"code":value["input"]}});
                socket.send(Message::Text(error.to_string().into())).await.unwrap();
                continue;
            }
            if value["input"]=="wrapped-error" {
                let error=json!({"type":"error","status_code":429,"headers":{"Retry-After":60},
                    "error":{"headers":{"Retry-After":"11","x-private":"fixture"},"code":"unknown"}});
                socket.send(Message::Text(error.to_string().into())).await.unwrap();
                continue;
            }
            let id=format!("ws_{}",state.ids.fetch_add(1,Ordering::SeqCst));
            let mut response=with_response_tier(&state,json!({"id":id,"status":"completed","model":"test-model","output":automatic_compaction_output(&value,&id),"usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2},"vendor":7}));
            if value["input"]=="next-answer" {
                response["output"]=json!([{"type":"message","role":"assistant","content":[{"type":"output_text","text":"second reply"}]}]);
                response["usage"]=json!({"input_tokens":1,"output_tokens":5,"total_tokens":6});
            }
            if socket.send(Message::Text(json!({"type":"response.created","response":response}).to_string().into())).await.is_err(){break;}
            if let Some(extra)=late.take() && socket.send(extra).await.is_err(){break;}
            for item in response["output"].as_array().unwrap() {
                if socket.send(Message::Text(json!({"type":"response.output_item.done","output_index":0,"item":item}).to_string().into())).await.is_err(){return;}
            }
            if value["input"] == "latency-fixture" {
                tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                if socket.send(Message::Text(json!({"type":"response.output_text.delta","delta":"OK"}).to_string().into())).await.is_err(){break;}
            }
            let event = json!({"type":"response.completed","response":response});
            let terminal = match value["input"].as_str() {
                Some("pretty-lf") => serde_json::to_string_pretty(&event).unwrap(),
                Some("pretty-crlf") => serde_json::to_string_pretty(&event).unwrap().replace('\n', "\r\n"),
                _ => event.to_string(),
            };
            let frame = if value["input"] == "binary-json" {
                Message::Binary(terminal.into_bytes().into())
            } else {
                Message::Text(terminal.into())
            };
            if socket.send(frame).await.is_err(){break;}
            match value["input"].as_str() {
                Some("ping-between-turns") => {
                    let ping = Bytes::from_static(b"between-turns");
                    if socket.send(Message::Ping(ping.clone())).await.is_err() { break; }
                    if !matches!(socket.recv().await, Some(Ok(Message::Pong(p))) if p == ping) { break; }
                    state.idle_pong.notify_one();
                }
                Some("duplicate-terminal") => {
                    if socket.send(Message::Text(event.to_string().into())).await.is_err(){break;}
                }
                Some("late-terminal") => late=Some(Message::Binary(event.to_string().into_bytes().into())),
                Some("late-error") => late=Some(Message::Text(json!({"type":"error","response_id":id,"error":{"code":"rate_limit_exceeded"}}).to_string().into())),
                _ => {}
            }
        }
        state.closed_sockets.fetch_add(1, Ordering::SeqCst);
    })
}
struct Fixture {
    _root: tempfile::TempDir,
    upstream: Arc<Upstream>,
    task: tokio::task::JoinHandle<()>,
    state: Arc<AdminState>,
    app: Router,
    base: String,
    account: String,
    key: String,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Fixture {
    async fn new(transport: &str) -> Self {
        Self::with_base_path(transport, "/prefix/v1").await
    }
    async fn with_base_path(transport: &str, path: &str) -> Self {
        let upstream = Arc::new(Upstream::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}{path}", listener.local_addr().unwrap());
        let upstream_app = Router::new()
            .route("/prefix/v1/responses", post(http).get(websocket))
            .fallback(http)
            .with_state(upstream.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, upstream_app).await.unwrap();
        });
        let root = tempfile::tempdir().unwrap();
        let state = AdminState::new_with_network(4317, root.path().join("accounts"), None, vec![])
            .await
            .unwrap();
        let app = router(state.clone(), root.path().join("web"));
        let key = state
            .operations
            .create_api_key(
                serde_json::from_value::<ApiKeyCreate>(
                    json!({"name":"caller","groupIds":[DEFAULT_GROUP]}),
                )
                .unwrap(),
            )
            .unwrap()
            .secret;
        let mut fixture = Self {
            _root: root,
            upstream,
            task,
            state,
            app,
            base,
            account: String::new(),
            key,
        };
        let (status,body)=fixture.admin("/api/accounts",json!({"name":"direct","source":"api-key","upstream":{"baseUrl":format!("{}/",fixture.base),"apiKey":"upstream-test-secret","transport":transport}})).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        fixture.account = body["id"].as_str().unwrap().into();
        assert_eq!(
            fixture.state.operations.snapshot()["accounts"][0]["enabled"],
            false
        );
        assert!(fixture.upstream.calls.lock().unwrap().is_empty());
        fixture.activate().await;
        fixture
    }
    fn revision(&self) -> u64 {
        self.state.operations.snapshot()["revision"]
            .as_u64()
            .unwrap()
    }
    async fn admin(&self, path: &str, value: Value) -> (StatusCode, Value) {
        let response = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(path)
                    .header("host", "127.0.0.1:4317")
                    .header("origin", "http://127.0.0.1:4317")
                    .header("content-type", "application/json")
                    .body(Body::from(value.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        (
            status,
            serde_json::from_slice(&body)
                .unwrap_or_else(|_| json!({"raw":String::from_utf8_lossy(&body)})),
        )
    }
    async fn activate(&self) {
        let (status, body) = self
            .admin(
                &format!("/api/accounts/{}/activation", self.account),
                json!({"revision":self.revision(),"enabled":true}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    async fn request(
        &self,
        method: &str,
        path: &str,
        body: impl Into<Body>,
        content_type: &str,
    ) -> Response {
        self.app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("host", "127.0.0.1:4317")
                    .header("authorization", format!("Bearer {}", self.key))
                    .header("content-type", content_type)
                    .header("cookie", "local-secret")
                    .body(body.into())
                    .unwrap(),
            )
            .await
            .unwrap()
    }
    async fn json(&self, path: &str, value: Value) -> (StatusCode, Value) {
        let r = self
            .request("POST", path, value.to_string(), "application/json")
            .await;
        let s = r.status();
        let bytes = to_bytes(r.into_body(), 64 * 1024 * 1024).await.unwrap();
        (s, serde_json::from_slice(&bytes).unwrap())
    }
}

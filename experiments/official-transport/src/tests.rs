use super::*;
use crate::operations::{ApiKeyCreate, DEFAULT_GROUP};
use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    http::{HeaderMap, Request as HttpRequest, StatusCode},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::json;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicUsize, Ordering},
};
use tower::ServiceExt;

static PORT: OnceLock<u16> = OnceLock::new();
pub(super) fn feed_url() -> String {
    format!("http://127.0.0.1:{}/appcast.xml", PORT.get().unwrap())
}
pub(super) fn base_url() -> String {
    format!("http://127.0.0.1:{}", PORT.get().unwrap())
}
fn token() -> String {
    token_for("test-account")
}
fn token_for(account: &str) -> String {
    let claims = json!({
        "sub":"local", "exp":crate::now_ms()/1000+3600,
        "https://api.openai.com/auth":{"chatgpt_account_id":account}
    });
    format!(
        "e30.{}.signature",
        URL_SAFE_NO_PAD.encode(claims.to_string())
    )
}

fn provider(binding: &Binding) -> Provider {
    Provider {
        execution: Default::default(),
        id: "openai".into(),
        model: "test-model".into(),
        base_url: ORIGIN.into(),
        auth: format!(
            "{}:{}:{}:{}",
            oauth::AUTH,
            oauth::fingerprint(&binding.identity),
            binding.mode,
            binding.generation
        ),
        forward_headers: vec![],
        required_headers: vec![],
        mcp_servers: vec![],
    }
}
#[test]
fn opt_in_is_strict_and_account_identity_is_checked() {
    let id = Uuid::new_v4();
    let mut credential = oauth::parse(&json!({"access_token":token()})).unwrap();
    let mut binding = Binding {
        mode: "managed".into(),
        identity: credential.identity.clone(),
        generation: id.to_string(),
    };
    let mut route = provider(&binding);
    let request = Request::parse(json!({"model":"test-model","input":"hello"})).unwrap();
    assert!(supported(&route, &request, &request.input));
    for options in [
        json!({"service_tier":"ultrafast"}),
        json!({"reasoning":{"effort":"custom_effort"}}),
    ] {
        let mut raw = options;
        raw["model"] = json!("test-model");
        raw["input"] = json!("hello");
        let guarded = Request::parse(raw).unwrap();
        assert!(!supported(&route, &guarded, &guarded.input));
    }
    verify(&route, &credential, &binding).unwrap();
    binding.generation = Uuid::new_v4().to_string();
    assert_eq!(
        verify(&route, &credential, &binding).unwrap_err().code,
        "OAUTH_IDENTITY_CHANGED"
    );
    binding.generation = id.to_string();
    credential.identity.expires_at = Some(1);
    assert_eq!(
        verify(&route, &credential, &binding).unwrap_err().code,
        "OAUTH_TOKEN_EXPIRED"
    );
    credential.identity.account_id = "other".into();
    assert_eq!(
        verify(&route, &credential, &binding).unwrap_err().code,
        "OAUTH_IDENTITY_CHANGED"
    );
    route.base_url.push_str(".invalid");
    assert!(!supported(&route, &request, &request.input));
}

#[tokio::test]
async fn relay_routes_synthetic_oauth_once_and_delivers_sse_and_json() {
    let temp = tempfile::tempdir().unwrap();
    let state = crate::admin::AdminState::new(4317, temp.path().join("accounts"), "a".repeat(64))
        .await
        .unwrap();
    let id = state.profiles.create("synthetic").await.unwrap().id;
    let auth = json!({"access_token":token()});
    let credential = oauth::parse(&auth).unwrap();
    state.profiles.import_credentials(id, auth).await.unwrap();
    let ops = &state.operations;
    ops.register_accounts(&[(id, "synthetic".into())]).unwrap();
    let generation = ops
        .set_account_proxy(
            id,
            ops.settings_revision(),
            crate::app_server_proxy::ProxyConfig {
                mode: crate::app_server_proxy::ProxyMode::Direct,
                url: String::new(),
            },
        )
        .unwrap();
    ops.finish_proxy_switch(id, generation.unwrap(), Ok(()));
    let binding = state.profiles.binding(id).await.unwrap().unwrap();
    ops.set_inference_route(id, ops.settings_revision(), Some(provider(&binding)))
        .unwrap();
    let key = ops
        .create_api_key(ApiKeyCreate {
            denied_models: vec![],
            fast_mode: false,
            name: "client".into(),
            group_ids: vec![DEFAULT_GROUP],
            models: vec!["test-model".into()],
            expires_in_days: None,
            max_concurrency: 1,
        })
        .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let pending = Arc::new(tokio::sync::Notify::new());
    let reached = pending.clone();
    let setting = std::env::var("BRIDGE_OFFICIAL_UA").unwrap_or_else(|_| "auto".into());
    let expected_ua = if setting == "auto" {
        format!(
            "Codex Desktop/{} (Mac OS 27.3.1; arm64) unknown (Codex Desktop; 28.1110.12)",
            env!("BRIDGE_OFFICIAL_BUILD_VERSION")
        )
    } else {
        setting.trim().to_owned()
    };
    let expected_name = if setting == "auto" {
        Some("Codex Desktop".to_owned())
    } else {
        user_agent::originator(&expected_ua).map(str::to_owned)
    };
    let ws_name = expected_name.clone();
    let ws_ua = expected_ua.clone();
    let ws_token = format!("Bearer {}", credential.access_token);
    let handler = move |headers: HeaderMap, body: Bytes| {
        let n = count.fetch_add(1, Ordering::SeqCst);
        let expected = format!("Bearer {}", credential.access_token);
        let reached = reached.clone();
        let expected_name = expected_name.clone();
        assert_eq!(
            headers.get_all("originator").iter().count(),
            usize::from(expected_name.is_some())
        );
        assert_eq!(
            headers.get("originator").map(|v| v.to_str().unwrap()),
            expected_name.as_deref()
        );
        assert!(!headers.contains_key(identity::TURN_STATE));
        assert_eq!(headers["x-client-request-id"], headers["thread-id"]);
        assert_eq!(
            headers["x-codex-window-id"],
            format!("{}:0", headers["thread-id"].to_str().unwrap())
        );
        assert_ne!(headers["x-client-request-id"], "private-request");
        assert!(!headers.contains_key("x-codex-installation-id"));
        assert_eq!(headers.get_all(USER_AGENT).iter().count(), 1);
        assert_eq!(headers[USER_AGENT], expected_ua);
        async move {
            assert_eq!(headers[AUTHORIZATION], expected);
            assert_eq!(headers["chatgpt-account-id"], "test-account");
            assert_eq!(headers["content-encoding"], "zstd");
            let decoded = zstd::stream::decode_all(&body[..]).unwrap();
            let body: Value = serde_json::from_slice(&decoded).unwrap();
            assert_eq!(
                body["client_metadata"].get("originator"),
                expected_name.map(Value::String).as_ref()
            );
            assert!(body["client_metadata"].get(identity::TURN_STATE).is_none());
            assert_eq!(
                headers["x-codex-turn-metadata"],
                body["client_metadata"]["x-codex-turn-metadata"]
                    .as_str()
                    .unwrap()
            );
            assert_eq!(
                headers["session-id"],
                body["prompt_cache_key"].as_str().unwrap()
            );
            assert_eq!(body["model"], "test-model");
            assert_eq!(body["store"], false);
            assert_eq!(body["stream"], true);
            assert!(body.get("previous_response_id").is_none());
            match n {
                0 => tests_desktop::assert_desktop_wire(&body),
                1 => {
                    assert!(body.get("instructions").is_none() && body.get("text").is_none());
                    assert_eq!(
                        body["reasoning"],
                        json!({"effort":"high","context":"all_turns"})
                    );
                    assert_eq!(body["tools"][0]["name"], "lookup");
                    assert_eq!(body["input"][2]["type"], "function_call_output");
                    assert_eq!(body["input"][2]["output"], "ok");
                }
                2 => {
                    reached.notify_one();
                    return std::future::pending().await;
                }
                3 => tests_desktop::assert_desktop_wire(&body),
                4 => {
                    return (
                        StatusCode::BAD_REQUEST,
                        [("content-type", "text/plain")],
                        "sensitive diagnostic".to_string(),
                    );
                }
                _ => assert_eq!(n, 0, "unexpected model replay"),
            }
            let result = json!({
                "id":format!("resp_{n}"),"status":"completed","object":"response","output":[],
                "usage":{"input_tokens":2,"output_tokens":1,"total_tokens":3}
            });
            let item = json!({"type":"message","id":"msg_local","role":"assistant",
                "content":[{"type":"output_text","text":"hello"}]});
            let data = [
                json!({"type":"response.metadata","headers":{"x-codex-turn-state":"private-http"},"metadata":{"private":"private-http"}}),
                json!({"type":"response.output_text.delta","delta":"hello"}),
                json!({"type":"response.output_item.done","item":item}),
                json!({"type":"response.completed","response":result}),
            ]
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect();
            (
                StatusCode::OK,
                [("content-type", "text/event-stream")],
                data,
            )
        }
    };
    let lookups = Arc::new(AtomicUsize::new(0));
    let feed_count = lookups.clone();
    let feed = move |headers: HeaderMap| {
        feed_count.fetch_add(1, Ordering::SeqCst);
        for key in [
            "authorization",
            "chatgpt-account-id",
            "cookie",
            "user-agent",
        ] {
            assert!(!headers.contains_key(key));
        }
        async {
            r#"<rss xmlns:sparkle="http://www.andymatuschak.org/xml-namespaces/sparkle"><channel><item><sparkle:shortVersionString>28.1110.12</sparkle:shortVersionString></item></channel></rss>"#
        }
    };
    let upgrades = Arc::new(AtomicUsize::new(0));
    let frames = Arc::new(AtomicUsize::new(0));
    let (attempts, seen) = (upgrades.clone(), frames.clone());
    let upgrade = move |ws: axum::extract::ws::WebSocketUpgrade, headers: HeaderMap| {
        use axum::response::IntoResponse;
        assert_eq!(
            headers.get_all("originator").iter().count(),
            usize::from(ws_name.is_some())
        );
        assert_eq!(
            headers.get("originator").map(|v| v.to_str().unwrap()),
            ws_name.as_deref()
        );
        let name = ws_name.clone();
        assert!(!headers.contains_key(identity::TURN_STATE));
        assert!(!headers.contains_key("content-encoding"));
        assert_eq!(headers["x-client-request-id"], headers["thread-id"]);
        assert_eq!(
            headers["x-codex-window-id"],
            format!("{}:0", headers["thread-id"].to_str().unwrap())
        );
        assert_ne!(headers["x-client-request-id"], "private-request");
        assert!(!headers.contains_key("x-codex-installation-id"));
        assert_eq!(headers[USER_AGENT], ws_ua);
        assert_eq!(headers[AUTHORIZATION], ws_token);
        assert_eq!(headers["chatgpt-account-id"], "test-account");
        let handshake: Value =
            serde_json::from_str(headers["x-codex-turn-metadata"].to_str().unwrap()).unwrap();
        assert_eq!(
            headers["session-id"],
            handshake["session_id"].as_str().unwrap()
        );
        assert_eq!(
            headers["thread-id"],
            handshake["thread_id"].as_str().unwrap()
        );
        assert_eq!(headers["openai-beta"], "responses_websockets=2026-02-06");
        let n = attempts.fetch_add(1, Ordering::SeqCst);
        let seen = seen.clone();
        async move {
            match n {
                0..=4 => StatusCode::METHOD_NOT_ALLOWED.into_response(),
                5..=8 => {
                    let mut response =
                        ws.on_upgrade(move |socket| mock_ws(socket, n, seen, handshake, name));
                    if n == 8 {
                        response.headers_mut().insert(
                            identity::TURN_STATE,
                            HeaderValue::from_static("private-handshake"),
                        );
                    }
                    response
                }
                _ => StatusCode::TOO_MANY_REQUESTS.into_response(),
            }
        }
    };
    let server = Router::new()
        .route("/responses", post(handler).get(upgrade))
        .route("/appcast.xml", get(feed));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    PORT.set(listener.local_addr().unwrap().port()).unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    state.start_official_transport();
    let app = crate::admin::router(state.clone(), temp.path().join("web"));
    let input = json!({"enabled":true, "accountIds":[id], "mode":"auto", "userAgent":(setting != "auto").then_some(&setting), "revision":0});
    let req = HttpRequest::post("/api/settings/transport")
        .header("host", "127.0.0.1:4317")
        .header("origin", "http://127.0.0.1:4317")
        .header("authorization", format!("Bearer {}", "a".repeat(64)))
        .header("content-type", "application/json")
        .body(Body::from(input.to_string()))
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let limit = Duration::from_secs(5);
    for n in 0..4 {
        if n == 3 {
            tokio::time::timeout(limit, websocket_request(state.clone(), &key.secret, false))
                .await
                .unwrap();
        }
        let mut payload =
            json!({"input":"local testing", "model":"test-model", "stream": n==1 || n==2});
        if n == 0 {
            payload = tests_desktop::desktop("http", false);
        }
        if n == 1 {
            payload["reasoning"] = json!({"effort":"low","summary":"none","context":"all_turns"});
            payload["client_metadata"] =
                json!({"originator":"caller-app","x-codex-turn-state":"caller-state"});
            payload["tools"] = json!([{"type":"function","name":"lookup","parameters":{"type":"object","properties":{}}}]);
            payload["input"] = json!([
                {"type":"configuration_update","reasoning":{"effort":"high"}},
                {"role":"user","content":"go"},
                {"type":"function_call","name":"lookup","call_id":"c1","arguments":"{}"},
                {"type":"function_call_output","call_id":"c1","output":"ok"}
            ]);
        }
        let req = HttpRequest::post("/v1/responses")
            .header("host", "127.0.0.1:4317")
            .header(USER_AGENT, "DownstreamClient/1.0")
            .header("originator", "caller-app")
            .header(identity::TURN_STATE, "caller-state")
            .header("x-codex-window-id", "private-window")
            .header("x-client-request-id", "private-request")
            .header("authorization", format!("Bearer {}", key.secret))
            .header("content-type", "application/json")
            .body(Body::from(payload.to_string()))
            .unwrap();
        let response = tokio::time::timeout(limit, app.clone().oneshot(req))
            .await
            .unwrap()
            .unwrap();
        let status = response.status();
        if n == 2 {
            assert_eq!(status, StatusCode::OK);
            tokio::time::timeout(limit, pending.notified())
                .await
                .unwrap();
            // The next request needs this same key's only concurrency slot.
            drop(response);
            continue;
        }
        let bytes = tokio::time::timeout(limit, to_bytes(response.into_body(), 65536))
            .await
            .unwrap()
            .unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(!text.contains("sensitive diagnostic"));
        assert!(!text.contains("private-http") && !text.contains("response.metadata"));
        match n {
            0 => {
                assert_eq!(status, StatusCode::OK, "{text}");
                let doc: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(doc["output"][0]["id"], "msg_local");
            }
            1 => assert!(
                text.contains("response.completed") && text.contains("response.output_text.delta"),
                "{text}"
            ),
            _ => assert_eq!(status, StatusCode::BAD_GATEWAY, "{text}"),
        }
    }
    // HTTP callers use the same WS upstream, even when the caller requests JSON or SSE.
    for n in 0..2 {
        let req = HttpRequest::post("/v1/responses")
            .header("host", "127.0.0.1:4317")
            .header(AUTHORIZATION, format!("Bearer {}", key.secret))
            .header("content-type", "application/json")
            .body(Body::from(
                if n == 1 {
                    tests_desktop::desktop("http", true)
                } else {
                    json!({"input":"ws from http","model":"test-model","stream":false})
                }
                .to_string(),
            ))
            .unwrap();
        let response = tokio::time::timeout(limit, app.clone().oneshot(req))
            .await
            .unwrap()
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 65536).await.unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert_eq!(status, StatusCode::OK, "{text}");
        assert!(text.contains(&format!("ws_{n}")), "{text}");
        assert_eq!(text.contains("response.completed"), n == 1);
        assert!(!text.contains("private-metadata"));
    }
    tokio::time::timeout(limit, websocket_request(state.clone(), &key.secret, true))
        .await
        .unwrap();
    let denied = HttpRequest::post("/v1/responses")
        .header("host", "127.0.0.1:4317")
        .header(AUTHORIZATION, format!("Bearer {}", key.secret))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"input":"rate limit","model":"test-model"}).to_string(),
        ))
        .unwrap();
    let response = tokio::time::timeout(limit, app.oneshot(denied))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(upgrades.load(Ordering::SeqCst), 10);
    assert_eq!(frames.load(Ordering::SeqCst), 6);
    assert_eq!(calls.load(Ordering::SeqCst), 5);
    state.shutdown.cancel();
    state.tasks.close();
    tokio::time::timeout(limit, state.tasks.wait())
        .await
        .unwrap();
    assert_eq!(
        temp.path()
            .join("accounts/official-transport-ua.json")
            .exists(),
        setting == "auto"
    );
    assert_eq!(
        lookups.load(Ordering::SeqCst),
        usize::from(setting == "auto")
    );
    let stats = ops.statistics(Default::default()).unwrap();
    let rows = stats["records"].as_array().unwrap();
    assert_eq!(
        rows.iter()
            .filter(|r| r["upstreamTransport"] == "sse")
            .count(),
        5
    );
    assert_eq!(rows.iter().filter(|r| r["outputTokens"] == 1).count(), 8);
    assert_eq!(
        rows.iter()
            .filter(|r| r["upstreamTransport"] == "ws")
            .count(),
        7
    );
    task.abort();
}

async fn mock_ws(
    mut socket: axum::extract::ws::WebSocket,
    connection: usize,
    seen: Arc<AtomicUsize>,
    handshake: Value,
    name: Option<String>,
) {
    use axum::extract::ws::Message;
    while let Some(Ok(Message::Text(text))) = socket.recv().await {
        let n = seen.fetch_add(1, Ordering::SeqCst);
        let body: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(body["type"], "response.create");
        assert_eq!(body["stream"], true);
        assert_eq!(body["store"], false);
        let metadata = &body["client_metadata"];
        assert_eq!(
            metadata.get("originator"),
            name.as_ref().map(|s| json!(s)).as_ref()
        );
        match n {
            3 => assert_eq!(metadata[identity::TURN_STATE], "private-2"),
            4 => assert_eq!(metadata[identity::TURN_STATE], "private-handshake"),
            _ => assert!(metadata.get(identity::TURN_STATE).is_none()),
        }
        assert_eq!(metadata["session_id"], handshake["session_id"]);
        assert_eq!(metadata["thread_id"], handshake["thread_id"]);
        assert_eq!(metadata["x-codex-window-id"], handshake["window_id"]);
        assert_eq!(
            metadata["x-codex-installation-id"],
            handshake["installation_id"]
        );
        if n == 5 {
            assert_ne!(metadata["turn_id"], handshake["turn_id"]);
        } else {
            assert_eq!(metadata["turn_id"], handshake["turn_id"]);
        }
        let input = body["input"].as_array().unwrap();
        match n {
            0 | 1 => {
                assert_eq!(connection, 5 + n);
                if n == 1 {
                    tests_desktop::assert_desktop_wire(&body);
                } else {
                    assert_eq!(input[0]["content"][0]["text"], "ws from http");
                }
            }
            2 => {
                assert_eq!(connection, 7);
                assert_eq!(input.len(), 1);
                assert!(body.get("previous_response_id").is_none());
            }
            3 => {
                assert_eq!(connection, 7);
                assert_eq!(body["previous_response_id"], "ws_2");
                assert_eq!(input.len(), 1);
                assert_eq!(input[0]["output"], "answer");
            }
            4 => {
                assert_eq!(connection, 8);
                assert!(body.get("previous_response_id").is_none());
                assert_eq!(input.len(), 5);
                assert_eq!(body["instructions"], "changed");
            }
            5 => {
                assert_eq!(connection, 8);
                assert_eq!(body["previous_response_id"], "ws_4");
                return;
            }
            _ => panic!("replayed request"),
        }
        let item = if n == 2 {
            json!({"type":"function_call","name":"lookup","call_id":"call_ws","arguments":"{}"})
        } else {
            json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"reply"}]})
        };
        for event in [
            json!({"type":"codex.response.metadata","headers":{"x-codex-turn-state":"private-wrong"}}),
            json!({"type":"response.metadata","headers":{"X-Codex-Turn-State":[format!("private-{n}")]},"metadata":{"test":"private-metadata"}}),
            json!({"type":"response.metadata","headers":{"x-codex-turn-state":"private-duplicate"}}),
            json!({"type":"response.output_item.done","item":item}),
            json!({"type":"response.completed","response":{"id":format!("ws_{n}"),"status":"completed","output":[],
                "usage":{"input_tokens":2,"output_tokens":1,"total_tokens":3}}}),
        ] {
            socket
                .send(Message::Text(event.to_string().into()))
                .await
                .unwrap();
        }
    }
}
async fn websocket_request(state: Arc<crate::admin::AdminState>, secret: &str, upstream_ws: bool) {
    use crate::network::{AccessPolicy, client_router};
    use futures_util::SinkExt;
    use tokio_tungstenite::{
        connect_async,
        tungstenite::{Message, client::IntoClientRequest},
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = client_router(
        state,
        AccessPolicy::new(&[format!("http://{addr}/v1")], &[]).unwrap(),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut req = format!("ws://{addr}/v1/responses")
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert(AUTHORIZATION, format!("Bearer {secret}").parse().unwrap());
    req.headers_mut()
        .insert("originator", HeaderValue::from_static("caller-app"));
    req.headers_mut().insert(
        identity::TURN_STATE,
        HeaderValue::from_static("caller-state"),
    );
    let (mut socket, _) = connect_async(req).await.unwrap();
    for n in 0..if upstream_ws { 4 } else { 1 } {
        let mut frame = json!({"type":"response.create","model":"test-model","input":[
            {"role":"user","content":[{"type":"input_text","text":"from ws"}]}
        ]});
        if !upstream_ws {
            frame = tests_desktop::desktop("ws", true);
        } else {
            frame["client_metadata"] =
                json!({"originator":"caller-app","x-codex-turn-state":"caller-state"});
            frame["tools"] = json!([{"type":"function","name":"lookup","parameters":{"type":"object","properties":{}}}]);
            if n > 0 {
                frame["previous_response_id"] = json!(format!("ws_{}", n + 1));
            }
            if n == 1 {
                frame["input"] =
                    json!([{"type":"function_call_output","call_id":"call_ws","output":"answer"}]);
            }
            if n >= 2 {
                frame["instructions"] = json!("changed");
            }
        }
        socket
            .send(Message::Text(frame.to_string().into()))
            .await
            .unwrap();
        loop {
            let msg = socket.next().await.unwrap().unwrap();
            assert!(!msg.to_text().unwrap().contains("private-"));
            let event: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
            assert_ne!(event["type"], "response.metadata");
            match event["type"].as_str().unwrap() {
                "response.completed" => {
                    assert!(n < 3);
                    assert_eq!(
                        event["response"]["id"],
                        if upstream_ws {
                            format!("ws_{}", n + 2)
                        } else {
                            "resp_3".into()
                        }
                    );
                    break;
                }
                "error" | "response.failed" => {
                    assert_eq!(n, 3, "{event}");
                    break;
                }
                _ => (),
            }
        }
    }
    socket.close(None).await.unwrap();
    task.abort();
}

struct MockSse(&'static str);
impl HttpTransport for MockSse {
    async fn execute(
        &self,
        _: codex_client::Request,
    ) -> std::result::Result<codex_client::Response, TransportError> {
        unreachable!()
    }
    async fn stream(
        &self,
        _: codex_client::Request,
    ) -> std::result::Result<codex_client::StreamResponse, TransportError> {
        let mut headers = HeaderMap::new();
        headers.insert(
            "content-type",
            HeaderValue::from_static("text/event-stream"),
        );
        let parts = self
            .0
            .as_bytes()
            .chunks(7)
            .map(|part| Ok(Bytes::from_static(part)));
        Ok(codex_client::StreamResponse {
            status: StatusCode::OK,
            headers,
            bytes: Box::pin(futures_util::stream::iter(parts)),
        })
    }
}

#[tokio::test(start_paused = true)]
async fn truncated_stream_fails_and_blocked_terminal_still_records_usage() {
    let req = || codex_client::Request::new(Method::POST, ENDPOINT.into());
    let mut observed = None;
    let (tx, mut rx) = mpsc::channel(1);
    let truncated = MockSse("data: {\"type\":\"response.created\"}\n\n");
    let error = stream(&truncated, req(), "test-model", &tx, &mut observed)
        .await
        .unwrap_err();
    assert_eq!(error.code, "UPSTREAM_INVALID_RESPONSE");
    assert!(observed.is_none());
    let terminal = MockSse(concat!(
        r#"data: {"type":"response.incomplete","response":{"id":"resp_1","usage":{"input_tokens":1,"output_tokens":2,"total_tokens":3}}}"#,
        "\n\n"
    ));
    let error = stream(&terminal, req(), "test-model", &tx, &mut observed)
        .await
        .unwrap_err();
    assert_eq!(error.code, "STREAM_BACKPRESSURE");
    assert_eq!(observed.take().unwrap().usage.unwrap().total_tokens, 3);
    assert_eq!(rx.recv().await.unwrap()["type"], "response.created");
    stream(&terminal, req(), "test-model", &tx, &mut observed)
        .await
        .unwrap();
    assert_eq!(observed.unwrap().outcome, "incomplete");
    assert_eq!(rx.recv().await.unwrap()["type"], "response.incomplete");
}

#[tokio::test]
#[ignore = "loopback TLS comparison via compare-tls.mjs"]
async fn local_client_hello() {
    use tokio::io::AsyncReadExt;
    if let Some(dir) = std::env::var_os("BRIDGE_TEST_TLS_DIR") {
        use std::io::Write;
        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        for (name, data) in [
            ("cert.pem", cert.cert.pem()),
            ("key.pem", cert.signing_key.serialize_pem()),
        ] {
            let mut file =
                std::fs::File::create_new(std::path::Path::new(&dir).join(name)).unwrap();
            file.write_all(data.as_bytes()).unwrap();
        }
    }
    for kind in ["http", "ws"] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = protocol::provider(
            format!("https://{}/v1", listener.local_addr().unwrap()),
            HeaderMap::new(),
        );
        let capture = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut header = [0; 5];
            stream.read_exact(&mut header).await.unwrap();
            assert_eq!(header[0], 22);
            let mut data = vec![0; u16::from_be_bytes([header[3], header[4]]) as usize];
            stream.read_exact(&mut data).await.unwrap();
            println!(
                "local-hello-{kind} {}{}",
                hex::encode(header),
                hex::encode(data)
            );
        };
        let dial = async {
            let direct = crate::app_server_proxy::ResolvedProxy::default();
            if kind == "http" {
                let req = api.build_request(Method::POST, codex_api::RESPONSES_PATH);
                let transport =
                    ReqwestTransport::new(client(&direct).unwrap()).without_request_logging();
                assert!(transport.stream(req).await.is_err());
            } else {
                assert!(
                    websocket::connect(
                        &api,
                        &direct,
                        websocket::Mode::Ws,
                        &mut identity::Turn::fresh(Uuid::new_v4())
                    )
                    .await
                    .is_err()
                );
            }
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(capture, dial);
        })
        .await
        .unwrap();
    }
}

#[test]
fn matching_id_requires_the_entire_input_and_output_prefix() {
    let mut items = [
        json!({"text":"question"}),
        json!({"text":"reply"}),
        json!({"text":"next"}),
    ];
    let cursor = pool::Cursor::completed(
        &items[..1],
        &json!({"id":"resp_a","output":[items[1]]}),
        &identity::Turn::fresh(Uuid::new_v4()),
    )
    .unwrap();
    assert!(cursor.matches(&items).unwrap());
    assert!(!cursor.matches(&items[..1]).unwrap());
    items[1]["text"] = json!("other reply");
    assert!(!cursor.matches(&items).unwrap());
    items[1]["text"] = json!("reply");
    items[0]["text"] = json!("other question");
    assert!(!cursor.matches(&items).unwrap());
}

#[test]
fn discard_private_metadata_and_reject_mixed_responses() {
    let mut events = Events::default();
    let mut usage = None;
    let mut metadata =
        json!({"type":"codex.response.metadata","headers":{"x-private":"sensitive"}});
    assert!(!events.observe("m", &mut metadata, &mut usage).unwrap());
    let mut created = json!({"type":"response.created","response":{"id":"a","headers":{},"client_metadata":{"id":"private"},"prompt_cache_key":"private"},"headers":{},"client_metadata":{"id":"private"}});
    assert!(events.observe("m", &mut created, &mut usage).unwrap());
    assert!(created.get("headers").is_none() && created["response"].get("headers").is_none());
    let mut different = json!({"type":"response.completed","response":{"id":"b"}});
    assert!(events.observe("m", &mut different, &mut usage).is_err());
    assert!(!created.to_string().contains("private"));
    assert!(usage.is_none());
}

#[tokio::test]
async fn websocket_uses_account_route_without_inheriting_process_proxy() {
    use crate::app_server_proxy::{ProxyConfig, ProxyMode};
    use codex_client::OutboundProxyRoute;
    for url in ["http://127.0.0.1:3142", "https://proxy.example:8443"] {
        let proxy = ProxyConfig {
            mode: ProxyMode::Custom,
            url: url.into(),
        }
        .validated()
        .unwrap()
        .resolved()
        .await
        .unwrap();
        assert_eq!(
            websocket::route(&proxy),
            OutboundProxyRoute::Proxy {
                url: url.into(),
                no_proxy: None
            }
        );
    }
    let proxy = ProxyConfig {
        mode: ProxyMode::Direct,
        url: String::new(),
    }
    .resolved()
    .await
    .unwrap();
    assert_eq!(websocket::route(&proxy), OutboundProxyRoute::Direct);
}

#[tokio::test]
async fn two_oauth_accounts_can_switch_independently_without_restarting() {
    let temp = tempfile::tempdir().unwrap();
    let state = crate::admin::AdminState::new(4317, temp.path().join("accounts"), "a".repeat(64))
        .await
        .unwrap();
    let profiles = &state.profiles;
    let ops = &state.operations;
    let key = ops
        .create_api_key(ApiKeyCreate {
            denied_models: vec![],
            fast_mode: false,
            name: "client".into(),
            group_ids: vec![DEFAULT_GROUP],
            models: vec!["test-model".into()],
            expires_in_days: None,
            max_concurrency: 1,
        })
        .unwrap();
    let mut jobs = vec![];
    for name in ["first", "second"] {
        let account = profiles.create(name).await.unwrap().id;
        profiles
            .import_credentials(account, json!({"access_token":token_for(name)}))
            .await
            .unwrap();
        let binding = profiles.binding(account).await.unwrap().unwrap();
        jobs.push(RequestJob {
            request_id: Uuid::new_v4(),
            account,
            access: ops.authenticate_api_key(&key.secret).unwrap(),
            provider: provider(&binding),
            model: "test-model".into(),
        });
    }
    let request = Request::parse(json!({"model":"test-model","input":"hello"})).unwrap();
    let choose = |i: usize| selected(profiles, &jobs[i], &request, &request.input);
    assert!(choose(0).await.is_none() && choose(1).await.is_none());
    let mut config = Settings {
        revision: 0,
        enabled: true,
        account_ids: vec![jobs[1].account],
        mode: websocket::Mode::Sse,
        user_agent: Some("Client/1".into()),
    };
    let saved = profiles
        .transport_settings(Some(config.clone()))
        .await
        .unwrap();
    assert_eq!(saved["accounts"].as_array().unwrap().len(), 2);
    assert!(choose(0).await.is_none());
    let dispatched = choose(1).await.unwrap();
    config.revision = 1;
    config.account_ids = vec![jobs[0].account];
    config.user_agent = Some("Client/2".into());
    profiles
        .transport_settings(Some(config.clone()))
        .await
        .unwrap();
    assert!(choose(0).await.is_some() && choose(1).await.is_none());
    assert_eq!(
        user_agent::get(profiles, &dispatched).await.unwrap(),
        "Client/1"
    );
    config.revision = 2;
    config.enabled = false;
    profiles.transport_settings(Some(config)).await.unwrap();
    assert!(choose(0).await.is_none() && choose(1).await.is_none());
}

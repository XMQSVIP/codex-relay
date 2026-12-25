use super::*;
use crate::operations::{ApiKeyCreate, DEFAULT_GROUP};
use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    http::{HeaderMap, Request as HttpRequest, StatusCode},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tower::ServiceExt;

static PORT: OnceLock<u16> = OnceLock::new();
pub(super) fn feed_url() -> String {
    format!("http://127.0.0.1:{}/appcast.xml", PORT.get().unwrap())
}
pub(super) fn loopback(mut req: codex_client::Request) -> codex_client::Request {
    assert_eq!(req.url, ENDPOINT);
    req.url = format!("http://127.0.0.1:{}/responses", PORT.get().unwrap());
    req
}
fn token() -> String {
    let claims = json!({
        "sub":"local", "exp":crate::now_ms()/1000+3600,
        "https://api.openai.com/auth":{"chatgpt_account_id":"test-account"}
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
    assert_eq!(accounts(&id.to_string()), vec![id]);
    for value in ["", "*", &format!("{id},oops")] {
        assert!(accounts(value).is_empty());
    }
    let mut credential = oauth::parse(&json!({"access_token":token()})).unwrap();
    let mut binding = Binding {
        mode: "managed".into(),
        identity: credential.identity.clone(),
        generation: id.to_string(),
    };
    let mut route = provider(&binding);
    let request = Request::parse(json!({"model":"test-model","input":"hello"})).unwrap();
    assert!(supported(&route, &request, &request.input));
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
    let handler = move |headers: HeaderMap, body: Bytes| {
        let n = count.fetch_add(1, Ordering::SeqCst);
        let expected = format!("Bearer {}", credential.access_token);
        let reached = reached.clone();
        assert_eq!(headers.get_all(USER_AGENT).iter().count(), 1);
        assert_eq!(headers[USER_AGENT], expected_ua);
        async move {
            assert_eq!(headers[AUTHORIZATION], expected);
            assert_eq!(headers["chatgpt-account-id"], "test-account");
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["model"], "test-model");
            assert_eq!(body["store"], false);
            assert_eq!(body["stream"], true);
            assert!(body.get("previous_response_id").is_none());
            match n {
                1 => {
                    assert_eq!(body["tools"][0]["name"], "lookup");
                    assert_eq!(body["input"][2]["type"], "function_call_output");
                    assert_eq!(body["input"][2]["output"], "ok");
                }
                2 => {
                    reached.notify_one();
                    return std::future::pending().await;
                }
                3 => assert_eq!(body["input"][0]["content"][0]["text"], "from ws"),
                4 => {
                    return (
                        StatusCode::TOO_MANY_REQUESTS,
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
    let server = Router::new()
        .route("/responses", post(handler))
        .route("/appcast.xml", get(feed));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    PORT.set(listener.local_addr().unwrap().port()).unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    ENABLED.set(vec![id]).unwrap();
    state
        .start_official_ua(temp.path().join("cache/ua.json"))
        .await;
    let app = crate::admin::router(state.clone(), temp.path().join("web"));
    let limit = Duration::from_secs(5);
    for n in 0..4 {
        if n == 3 {
            tokio::time::timeout(limit, websocket_request(state.clone(), &key.secret))
                .await
                .unwrap();
        }
        let mut payload =
            json!({"input":"local testing", "model":"test-model", "stream": n==1 || n==2});
        if n == 1 {
            payload["tools"] = json!([{"type":"function","name":"lookup","parameters":{"type":"object","properties":{}}}]);
            payload["input"] = json!([
                {"role":"user","content":"go"},
                {"type":"function_call","name":"lookup","call_id":"c1","arguments":"{}"},
                {"type":"function_call_output","call_id":"c1","output":"ok"}
            ]);
        }
        let req = HttpRequest::post("/v1/responses")
            .header("host", "127.0.0.1:4317")
            .header(USER_AGENT, "DownstreamClient/1.0")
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
            _ => assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{text}"),
        }
    }
    assert_eq!(calls.load(Ordering::SeqCst), 5);
    state.shutdown.cancel();
    state.tasks.close();
    tokio::time::timeout(limit, state.tasks.wait())
        .await
        .unwrap();
    assert_eq!(
        temp.path().join("cache/ua.json").exists(),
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
    assert_eq!(rows.iter().filter(|r| r["outputTokens"] == 1).count(), 3);
    task.abort();
}

async fn websocket_request(state: Arc<crate::admin::AdminState>, secret: &str) {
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
    let (mut socket, _) = connect_async(req).await.unwrap();
    let frame = json!({"type":"response.create","model":"test-model","input":[
        {"role":"user","content":[{"type":"input_text","text":"from ws"}]}
    ]});
    socket
        .send(Message::Text(frame.to_string().into()))
        .await
        .unwrap();
    loop {
        let msg = socket.next().await.unwrap().unwrap();
        let event: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
        match event["type"].as_str().unwrap() {
            "response.completed" => {
                assert_eq!(event["response"]["id"], "resp_3");
                break;
            }
            "error" | "response.failed" => panic!("{event}"),
            _ => (),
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
    let error = stream(&truncated, req(), &tx, &mut observed)
        .await
        .unwrap_err();
    assert_eq!(error.code, "UPSTREAM_INVALID_RESPONSE");
    assert!(observed.is_none());
    let terminal = MockSse(concat!(
        r#"data: {"type":"response.incomplete","response":{"id":"resp_1","usage":{"input_tokens":1,"output_tokens":2,"total_tokens":3}}}"#,
        "\n\n"
    ));
    let error = stream(&terminal, req(), &tx, &mut observed)
        .await
        .unwrap_err();
    assert_eq!(error.code, "STREAM_BACKPRESSURE");
    assert_eq!(observed.take().unwrap().usage.unwrap().total_tokens, 3);
    assert_eq!(rx.recv().await.unwrap()["type"], "response.created");
    stream(&terminal, req(), &tx, &mut observed).await.unwrap();
    assert_eq!(observed.unwrap().outcome, "incomplete");
    assert_eq!(rx.recv().await.unwrap()["type"], "response.incomplete");
}

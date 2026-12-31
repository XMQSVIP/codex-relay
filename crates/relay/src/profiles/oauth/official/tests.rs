use super::tests_media::{FRAME, WAV};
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

mod composer;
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
pub(super) fn token_for(account: &str) -> String {
    let claims = json!({
        "sub":"local", "exp":crate::now_ms()/1000+3600,
        "https://api.openai.com/auth":{"chatgpt_account_id":account,"chatgpt_plan_type":"plus"}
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
        assert!(supported(&route, &guarded, &guarded.input));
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
            models: vec!["test-model".into(), super::tests_steer::LITE.into()],
            expires_in_days: None,
            max_concurrency: 1,
        })
        .unwrap();
    let audio = Request::parse(json!({"model":"test-model","input":[{"role":"user","content":[{"type":"input_audio","audio_url":WAV}]}]})).unwrap();
    let job = RequestJob {
        request_id: Uuid::new_v4(),
        account: id,
        access: ops.authenticate_api_key(&key.secret).unwrap(),
        provider: provider(&binding),
        model: "test-model".into(),
    };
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
    let before_compact = Arc::new(OnceLock::<Value>::new());
    let capture = before_compact.clone();
    let handler = move |headers: HeaderMap, body: Bytes| {
        let capture = capture.clone();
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
            assert_eq!(headers[ACCEPT], "text/event-stream");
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
                0 => {
                    tests_desktop::assert_desktop_wire(&body);
                    if std::env::var_os("BRIDGE_TEST_DESKTOP_FIXTURES").is_none() {
                        assert_eq!(body["reasoning"]["effort"], "medium");
                    }
                    capture.set(body.clone()).unwrap();
                    // The SSE response headers are still pending during this wait.
                    tokio::time::sleep(Duration::from_millis(60)).await;
                }
                1 => {
                    assert!(body.get("instructions").is_none() && body.get("text").is_none());
                    assert_eq!(
                        body["reasoning"],
                        json!({"effort":"high","context":"all_turns"})
                    );
                    assert_eq!(body["tools"][0]["name"], "lookup");
                    assert_eq!(body["input"][2]["type"], "function_call_output");
                    let context = &body["input"][0]["content"][0];
                    assert_eq!(context["type"], "input_text");
                    let text = context["text"].as_str().unwrap();
                    assert!(text.starts_with("# Files mentioned by the user:\n"));
                    assert!(text.contains("\n> # Document\n"));
                    assert!(text.ends_with("\n## My request:\n"));
                    assert!(!body.to_string().contains("notes.md"));
                    assert_eq!(
                        body["input"][0]["content"][1],
                        json!({"type":"input_text","text":"go"})
                    );
                    assert_eq!(
                        body["input"][0]["content"][2],
                        json!({"type":"input_image","image_url":FRAME,"detail":"original"})
                    );
                    assert_eq!(
                        body["input"][2]["output"],
                        json!([{"type":"input_text","text":"ok"},{"type":"input_audio","audio_url":WAV}])
                    );
                    assert!(!body.to_string().contains("file-relay-"));
                }
                2 => {
                    assert_eq!(body["reasoning"]["effort"], "low");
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
                5 => return (StatusCode::BAD_REQUEST, [("content-type","application/json")],
                    json!({"error":{"code":"context_length_exceeded","message":"sensitive diagnostic"}}).to_string()),
                6 | 7 => {
                    let event = json!({"type":"response.failed","response":{"id":"failed-local",
                        "usage":{"input_tokens":7,"output_tokens":3,"total_tokens":10},"error":{
                        "code":"policy_capacity_unavailable", "message":"sensitive diagnostic",
                        "headers":{"Retry-After":"17","X-Secret":"private-http"}}}});
                    return (StatusCode::OK, [("content-type","text/event-stream")],format!("data: {event}\n\n"));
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
            let mime = if n == 0 {
                "application/json"
            } else {
                "text/event-stream"
            };
            (StatusCode::OK, [("content-type", mime)], data)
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
    let sse_steer = Arc::new(super::tests_steer::Http::default());
    let barriers = sse_steer.clone();
    let upgrade = move |ws: axum::extract::ws::WebSocketUpgrade, headers: HeaderMap| {
        use axum::response::IntoResponse;
        let handshake: Value =
            serde_json::from_str(headers["x-codex-turn-metadata"].to_str().unwrap()).unwrap();
        let native = handshake["installation_id"] == composer::NATIVE_INSTALL;
        let originator = if native {
            Some("Codex Desktop")
        } else {
            ws_name.as_deref()
        };
        assert_eq!(
            headers.get_all("originator").iter().count(),
            usize::from(originator.is_some())
        );
        assert_eq!(
            headers.get("originator").map(|v| v.to_str().unwrap()),
            originator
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
        assert_eq!(
            headers[USER_AGENT],
            if native {
                super::tests_accounts::NATIVE_UA
            } else {
                &ws_ua
            }
        );
        assert_eq!(headers[AUTHORIZATION], ws_token);
        assert_eq!(headers["chatgpt-account-id"], "test-account");
        let sample = handshake["thread_source"] == "composer_predictions";
        assert!(!native || sample);
        if !sample {
            assert_eq!(
                headers["session-id"],
                handshake["session_id"].as_str().unwrap()
            );
        }
        assert_eq!(
            headers["thread-id"],
            handshake["thread_id"].as_str().unwrap()
        );
        assert_eq!(headers["openai-beta"], "responses_websockets=2026-02-06");
        // The HTTP rejection and two SSE capacity cases also decline upgrade.
        // Keep the fixture's numbered WS scenarios independent of these cases.
        let attempt = if sample {
            0
        } else {
            attempts.fetch_add(1, Ordering::SeqCst)
        };
        let n = match attempt {
            0..=7 => 0,
            8..=12 => attempt - 3,
            // The explicit full-history request after a lost cursor has its own connection.
            _ => attempt - 4,
        };
        let seen = seen.clone();
        let barriers = barriers.clone();
        async move {
            if sample {
                return composer::upgrade(ws, headers, &handshake);
            }
            match n {
                0..=4 | 12 => StatusCode::METHOD_NOT_ALLOWED.into_response(),
                17 | 18 if crate::native_cache::enabled() => {
                    assert_eq!(headers["x-codex-beta-features"], "remote_compaction_v2");
                    let mut response = ws
                        .on_upgrade(move |socket| super::tests_compact::upstream(socket, n == 18));
                    response.headers_mut().insert(
                        identity::TURN_STATE,
                        HeaderValue::from_static("private-socket-state"),
                    );
                    response
                }
                10 | 11 | 13..=16 => {
                    ws.on_upgrade(move |socket| super::tests_steer::upstream(socket, n, barriers))
                }
                5..=9 => {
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
    let image_count = Arc::new(AtomicUsize::new(0));
    let image_calls = image_count.clone();
    use axum::response::IntoResponse;
    fn masked_edit(boundary: &str, filename: &str) -> Vec<u8> {
        let mut bytes=format!("--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ntest-model\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\ntest image\r\n").into_bytes();
        let png = base64::engine::general_purpose::STANDARD
            .decode(FRAME.split_once(',').unwrap().1)
            .unwrap();
        for field in ["image", "mask"] {
            bytes.extend(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"{filename}\"\r\nContent-Type: image/png\r\n\r\n").as_bytes());
            bytes.extend(&png);
            bytes.extend(b"\r\n");
        }
        bytes.extend(format!("--{boundary}--\r\n").as_bytes());
        bytes
    }
    let images = move |headers: HeaderMap, body: Bytes| {
        let n = image_calls.fetch_add(1, Ordering::SeqCst);
        async move {
            assert_eq!(headers["chatgpt-account-id"], "test-account");
            assert!(
                headers[AUTHORIZATION]
                    .to_str()
                    .unwrap()
                    .starts_with("Bearer e30.")
            );
            assert!(!headers.contains_key("session-id"));
            let meta: Value =
                serde_json::from_str(headers["x-codex-turn-metadata"].to_str().unwrap()).unwrap();
            assert_eq!(
                headers["x-codex-image-turn-id"],
                meta["turn_id"].as_str().unwrap()
            );
            if n == 5 {
                let boundary =
                    multer::parse_boundary(headers["content-type"].to_str().unwrap()).unwrap();
                assert_ne!(boundary, "private-caller");
                assert_eq!(body, masked_edit(&boundary, "image.png"));
                return axum::Json(json!({"data":[{"b64_json":FRAME.split_once(',').unwrap().1}]}))
                    .into_response();
            }
            let v: Value = serde_json::from_slice(&body).unwrap();
            assert!(!v.to_string().contains("private-caller"));
            assert_eq!(v["prompt"], "test image");
            assert_eq!(v["quality"], "high");
            assert_eq!(v["model"], "test-model");
            assert_eq!(v.get("images").is_some(), n == 1);
            if n == 1 {
                assert_eq!(v["images"], json!([{"image_url":FRAME}]));
            }
            if n == 2 {
                return (
                    StatusCode::BAD_REQUEST,
                    axum::Json(json!({"error":{"message":"bad"}})),
                )
                    .into_response();
            }
            if n == 3 {
                assert_eq!(v["image"], FRAME);
                assert_eq!(v["mask"], FRAME);
            }
            if n == 4 {
                assert_eq!(v["stream"], true);
                assert_eq!(v["partial_images"], 1);
                return ([("content-type","text/event-stream")],
                    "data: {\"type\":\"image_generation.partial_image\",\"b64_json\":\"abc\"}\n\ndata: {\"type\":\"image_generation.completed\",\"b64_json\":\"def\",\"usage\":{\"output_tokens\":9}}\n\n").into_response();
            }
            (
                StatusCode::OK,
                axum::Json(json!({"data":[{"b64_json":FRAME.split_once(',').unwrap().1}]})),
            )
                .into_response()
        }
    };
    let mock = sse_steer.clone();
    let regular = handler;
    let handler = move |headers: HeaderMap, body: Bytes| {
        let regular = regular.clone();
        let before_compact = before_compact.clone();
        let mock = mock.clone();
        async move {
            if headers
                .get("x-codex-turn-metadata")
                .is_some_and(|h| h.to_str().is_ok_and(|v| v.contains("composer_predictions")))
            {
                return composer::reply(&headers, &body);
            }
            if headers.contains_key("x-codex-beta-features") {
                let payload: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(
                    payload["input"].as_array().unwrap().last().unwrap()["type"],
                    "compaction_trigger"
                );
                assert_eq!(headers["x-codex-beta-features"], "remote_compaction_v2");
                if payload["instructions"] == "standalone privacy check" {
                    assert!(!payload.to_string().contains("private-caller"));
                    assert_eq!(payload["input"][0]["encrypted_content"], "opaque-message");
                    assert_eq!(payload["input"][0]["content"][0]["text"], "keep");
                    assert_eq!(
                        payload["tools"][0]["parameters"]["properties"]["user_id"]["type"],
                        "string"
                    );
                    assert_eq!(
                        payload["client_metadata"]["originator"].as_str(),
                        headers.get("originator").map(|v| v.to_str().unwrap())
                    );
                }
                if payload.to_string().contains("test-input-24688") {
                    let before = before_compact.get().unwrap();
                    let meta = &payload["client_metadata"];
                    let old = &before["client_metadata"];
                    assert_eq!(payload["tools"], before["tools"]);
                    assert_eq!(payload["reasoning"], before["reasoning"]);
                    assert_eq!(payload["prompt_cache_key"], before["prompt_cache_key"]);
                    assert!(!payload.to_string().contains("wire-canary-9475-"));
                    let mut items = payload["input"].as_array().unwrap().clone();
                    items.pop();
                    assert_eq!(Value::Array(items), before["input"]);
                    let details = |m: &Value| {
                        serde_json::from_str::<Value>(m["x-codex-turn-metadata"].as_str().unwrap())
                            .unwrap()
                    };
                    assert_eq!(details(meta)["request_kind"], "compaction");
                    for field in [
                        "session_id",
                        "thread_id",
                        "context_window_id",
                        "window_number",
                        "window_id",
                    ] {
                        assert_eq!(details(meta)[field], details(old)[field], "{field}");
                    }
                    assert_eq!(headers["session-id"], old["session_id"].as_str().unwrap());
                    assert_eq!(headers["thread-id"], old["thread_id"].as_str().unwrap());
                    assert_eq!(
                        headers["x-codex-window-id"],
                        old["x-codex-window-id"].as_str().unwrap()
                    );
                }
                axum::Json(json!({"id":"cmp_test","object":"response.compaction","output":[{"type":"compaction","encrypted_content":"opaque"}]})).into_response()
            } else if !headers.contains_key("x-codex-turn-metadata")
                && headers.contains_key("content-encoding")
            {
                super::tests_accounts::diagnostics(headers, body)
            } else {
                if mock.enabled() {
                    mock.serve(body)
                } else {
                    regular(headers, body).await.into_response()
                }
            }
        }
    };
    let server = Router::new()
        .merge(super::tests_features::routes())
        .merge(super::tests_accounts::routes())
        .route("/images/generations", post(images.clone()))
        .route("/images/edits", post(images))
        .route("/responses", post(handler).get(upgrade))
        .route("/appcast.xml", get(feed));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    PORT.set(listener.local_addr().unwrap().port()).unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    state.start_official_transport();
    let app = crate::admin::router(state.clone(), temp.path().join("web"));
    let config = |secret: &str, model: &str| {
        let request = HttpRequest::get(format!("/v1/predictions/config?model={model}"))
            .header("host", "127.0.0.1:4317")
            .header(AUTHORIZATION, format!("Bearer {secret}"))
            .header("thread-id", "local-only")
            .body(Body::empty())
            .unwrap();
        app.clone().oneshot(request)
    };
    assert_eq!(
        config("invalid", "test-model").await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        config(&key.secret, "forbidden").await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(super::tests_accounts::PREDICTIONS.load(Ordering::SeqCst), 0);
    assert_eq!(
        config(&key.secret, "test-model").await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let home = state.profiles.home(id);
    std::fs::write(home.join("installation_id"), composer::NATIVE_INSTALL).unwrap();
    let mut backend = crate::backend::Backend::test_backend();
    backend.native_identity =
        crate::backend::NativeIdentity::read(&home, super::tests_accounts::NATIVE_UA).await;
    let backend = Arc::new(backend);
    state.profiles.track_client(id, &backend);
    let (first, second) = tokio::join!(
        config(&key.secret, "test-model"),
        config(&key.secret, "test-model")
    );
    for res in [first.unwrap(), second.unwrap()] {
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()["cache-control"], "no-store");
        let value: Value =
            serde_json::from_slice(&to_bytes(res.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(value["prompt_version"], "fixture-v1");
        assert_eq!(value["prediction_reasoning_effort"], "high");
        assert!(value["prediction_model"].is_null());
        assert!(value.get("private_field").is_none());
    }
    let blocked = config(&key.secret, super::tests_steer::LITE).await.unwrap();
    let body: Value =
        serde_json::from_slice(&to_bytes(blocked.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(body, json!({"is_enabled":false}));
    assert_eq!(super::tests_accounts::PREDICTIONS.load(Ordering::SeqCst), 1);
    composer::exercise(&state, &job, &app, &key.secret, Some(backend)).await;
    assert!(
        !home
            .parent()
            .unwrap()
            .join("official-transport-installation-id")
            .exists()
    );
    assert_eq!(
        config(&key.secret, "test-model").await.unwrap().status(),
        StatusCode::OK
    );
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
    // A transport change must not keep serving A's cached account metadata.
    assert_eq!(
        config(&key.secret, "test-model").await.unwrap().status(),
        StatusCode::OK
    );
    assert_eq!(super::tests_accounts::PREDICTIONS.load(Ordering::SeqCst), 2);
    let limit = Duration::from_secs(5);
    composer::exercise(&state, &job, &app, &key.secret, None).await;
    let enhanced = Request::parse(json!({"model":"test-model","input":"test","reasoning":{"effort":"custom_effort"},"service_tier":"ultrafast"})).unwrap();
    let mut catalog_provider = job.provider.clone();
    let catalog = account::catalog::parse(&json!({"models":[{"slug":"test-model", "default_reasoning_level":2048,
        "supported_reasoning_levels":[{"effort":2048},{"reasoning_effort":"custom_effort"},{"effort":-1}]}]}),&mut catalog_provider,Some("test-model")).unwrap();
    assert_eq!(catalog.models[0]["defaultReasoningEffort"], "2048");
    assert_eq!(
        catalog.models[0]["supportedReasoningEfforts"][0]["reasoningEffort"],
        "2048"
    );
    assert_eq!(
        catalog.models[0]["supportedReasoningEfforts"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let numeric =
        Request::parse(json!({"model":"test-model","input":"test","reasoning":{"effort":2048}}))
            .unwrap();
    let unlisted =
        Request::parse(json!({"model":"test-model","input":"test","reasoning":{"effort":2049}}))
            .unwrap();
    let choose = || selected(&state.profiles, &job, ops, &audio, &audio.input);
    assert!(matches!(choose().await, Err(e) if e.code == "CAPABILITY_UNAVAILABLE"));
    for (stale, modalities, supported) in [
        (true, json!(["audio"]), false),
        (false, json!(["image"]), false),
        (false, json!(["audio", "image"]), true),
    ] {
        ops.publish_capabilities(
            id,
            crate::operations::NativeCapabilities {
                checked_at: crate::now_ms(),
                provider: crate::operations::runtime::fingerprint(&job.provider),
                stale,
                installation: "mock-generation".into(),
                models: vec![json!({"id":"test-model","defaultReasoningEffort":2048,"inputModalities":modalities,"serviceTiers":[{"id":"ultrafast"}],"supportedReasoningEfforts":[{"reasoningEffort":"custom_effort"},{"reasoningEffort":2048}]})],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(matches!(choose().await, Ok(Some(_))), supported);
        assert_eq!(
            ops.transport_default_effort(&job, "mock-generation")
                .as_deref(),
            (!stale).then_some("2048")
        );
        assert_eq!(
            ops.transport_default_effort(&job, account::GENERATION),
            None
        );
        assert_eq!(catalog_allows(ops, &job, &numeric), !stale);
        assert!(!catalog_allows(ops, &job, &unlisted));
        if !supported {
            assert!(matches!(choose().await, Err(e) if e.code == "CAPABILITY_UNAVAILABLE"));
        }
        assert_eq!(
            matches!(
                selected(&state.profiles, &job, ops, &enhanced, &enhanced.input).await,
                Ok(Some(_))
            ),
            !stale
        );
    }
    for (field, value) in [
        ("max_output_tokens", json!(64)),
        ("context_management", json!([{"type":"compaction"}])),
    ] {
        let req =
            Request::parse(json!({"model":"test-model","input":"hello", (field):value})).unwrap();
        assert!(
            matches!(selected(&state.profiles, &job, ops, &req, &req.input).await,
            Err(e) if e.code == "INVALID_INPUT" && e.message.contains(field))
        );
    }
    let empty = Request::parse(json!({"model":"test-model","input":"hello","context_management":[],"max_output_tokens":null})).unwrap();
    assert!(
        selected(&state.profiles, &job, ops, &empty, &empty.input)
            .await
            .unwrap()
            .is_some()
    );
    super::tests_accounts::exercise(&state, &job).await;
    for default in ["unlisted", "medium"] {
        ops.publish_capabilities(id, crate::operations::NativeCapabilities {
            checked_at: crate::now_ms(),
            provider: crate::operations::runtime::fingerprint(&job.provider),
            installation: account::GENERATION.into(),
            models: vec![json!({"id":"test-model", "defaultReasoningEffort":default,
                "inputModalities":["text","audio","image"], "serviceTiers":[{"id":"ultrafast"}],
                "supportedReasoningEfforts":[{"reasoningEffort":"medium"},{"reasoningEffort":"high"},{"reasoningEffort":"custom_effort"},{"reasoningEffort":"2048"}]})],
            ..Default::default()
        }).unwrap();
        assert_eq!(
            ops.transport_default_effort(&job, account::GENERATION)
                .as_deref(),
            (default == "medium").then_some("medium")
        );
    }
    let upload = HttpRequest::post("/v1/files").header("host","127.0.0.1:4317")
        .header(AUTHORIZATION,format!("Bearer {}",key.secret)).header("content-type","multipart/form-data; boundary=m")
        .body(Body::from("--m\r\nContent-Disposition: form-data; name=\"file\"; filename=\"notes.md\"\r\nContent-Type: text/markdown\r\n\r\n# Document\r\n--m--\r\n")).unwrap();
    let uploaded = app.clone().oneshot(upload).await.unwrap();
    assert_eq!(uploaded.status(), StatusCode::OK);
    let file: Value =
        serde_json::from_slice(&to_bytes(uploaded.into_body(), 4096).await.unwrap()).unwrap();
    for n in 0..7 {
        if n == 3 {
            tokio::time::timeout(limit, websocket_request(state.clone(), &key.secret, false))
                .await
                .unwrap();
        }
        let mut payload =
            json!({"input":"local testing", "model":"test-model", "stream": matches!(n,1|2|6)});
        if n == 0 {
            payload = tests_desktop::desktop("http", false);
        }
        if n == 2 {
            payload["reasoning"] = json!({"effort":"none"});
        }
        if n == 1 {
            payload["reasoning"] = json!({"effort":"low","summary":"none","context":"all_turns"});
            payload["client_metadata"] =
                json!({"originator":"caller-app","x-codex-turn-state":"caller-state"});
            payload["tools"] = json!([{"type":"function","name":"lookup","parameters":{"type":"object","properties":{}}}]);
            payload["input"] = json!([
                {"type":"configuration_update","reasoning":{"effort":"high"}},
                {"role":"user","content":[{"type":"input_text","text":"go"},{"type":"input_file","file_id":file["id"]},{"type":"input_image","image_url":FRAME,"detail":"original"}]},
                {"type":"function_call","name":"lookup","call_id":"c1","arguments":"{}"},
                {"type":"function_call_output","call_id":"c1","output":[{"type":"input_text","text":"ok"},{"type":"input_audio","audio_url":WAV}]}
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
        if n == 5 {
            assert_eq!(response.headers()["retry-after"], "17");
        }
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
                if std::env::var_os("BRIDGE_TEST_DESKTOP_FIXTURES").is_none() {
                    let req = HttpRequest::post("/v1/responses/compact")
                        .header("host", "127.0.0.1:4317")
                        .header(AUTHORIZATION, format!("Bearer {}", key.secret))
                        .header("content-type", "application/json")
                        .body(Body::from(payload.to_string()))
                        .unwrap();
                    let response = app.clone().oneshot(req).await.unwrap();
                    assert_eq!(response.status(), StatusCode::OK);
                    let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
                    assert_eq!(
                        serde_json::from_slice::<Value>(&bytes).unwrap()["output"][0]["encrypted_content"],
                        "opaque"
                    );
                }
            }
            1 => assert!(
                text.contains("response.completed") && text.contains("response.output_text.delta"),
                "{text}"
            ),
            4 => {
                assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
                assert!(text.contains("context_length_exceeded"));
            }
            5 => {
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{text}");
                assert!(text.contains("policy_capacity_unavailable"));
            }
            6 => {
                assert_eq!(status, StatusCode::OK, "{text}");
                assert!(
                    text.contains("response.failed")
                        && text.contains("policy_capacity_unavailable"),
                    "{text}"
                );
                assert!(text.contains("Retry-After") && text.contains("17"));
                assert!(text.contains(r#""total_tokens":10"#));
            }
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
                    json!({"input":[{"role":"user","content":[{"type":"input_text","text":"ws from http"},{"type":"input_audio","audio_url":WAV}]}],"model":"test-model","stream":false})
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
    for n in 0..6 {
        let mut body = json!({"model":"test-model","prompt":"test image","quality":"high"});
        if n == 3 {
            body["mask"] = json!(FRAME);
        }
        if n == 4 {
            body["stream"] = json!(true);
            body["partial_images"] = json!(1);
            body["user"] = json!("private-caller");
            body["metadata"] = json!({"email":"private-caller"});
        }
        let path = if matches!(n, 1 | 3 | 5) {
            body["image"] = json!(FRAME);
            "/v1/images/edits"
        } else {
            "/v1/images/generations"
        };
        let (mime, payload) = if n == 5 {
            (
                "multipart/form-data; boundary=private-caller",
                masked_edit("private-caller", "private-caller.png"),
            )
        } else {
            ("application/json", serde_json::to_vec(&body).unwrap())
        };
        let req = HttpRequest::post(path)
            .header("host", "127.0.0.1:4317")
            .header(AUTHORIZATION, format!("Bearer {}", key.secret))
            .header("content-type", mime)
            .body(Body::from(payload))
            .unwrap();
        let response = app.clone().oneshot(req).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = to_bytes(response.into_body(), 65536).await.unwrap();
        assert_eq!(
            status,
            if n == 2 {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::OK
            },
            "{body:?}"
        );
        assert_eq!(headers["x-codex-relay-upstream-transport"], "official-http");
        if n == 4 {
            assert_eq!(headers["content-type"], "text/event-stream");
            let stream = std::str::from_utf8(&body).unwrap();
            assert!(stream.contains("image_generation.partial_image"));
            assert!(stream.contains("image_generation.completed"));
        }
    }
    assert_eq!(image_count.load(Ordering::SeqCst), 6);
    super::tests_features::exercise(&app, &key.secret, state.clone()).await;
    tokio::time::timeout(
        Duration::from_secs(8),
        super::tests_steer::exercise(state.clone(), &key.secret, sse_steer),
    )
    .await
    .unwrap();
    super::tests_compact::standalone(&app, &key.secret).await;
    let compact_trials = if crate::native_cache::enabled() {
        tokio::time::timeout(limit, super::tests_compact::exercise(&app, &key.secret))
            .await
            .unwrap();
        2
    } else {
        0
    };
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
    assert_eq!(upgrades.load(Ordering::SeqCst), 22 + compact_trials);
    assert_eq!(frames.load(Ordering::SeqCst), 8);
    assert_eq!(calls.load(Ordering::SeqCst), 8);
    let now = crate::now_ms();
    let soon = now + 3400_000;
    assert!(
        !state
            .profiles
            .official_refresh_due(id, soon, &json!({}))
            .await
    );
    state.profiles.import_credentials(id,json!({"tokens":{"access_token":token(),"id_token":token(),"refresh_token":"synthetic-refresh","account_id":"test-account"}})).await.unwrap();
    assert!(
        !state
            .profiles
            .official_refresh_due(id, now, &json!({}))
            .await
    );
    assert!(
        state
            .profiles
            .official_refresh_due(id, soon, &json!({}))
            .await
    );
    assert!(
        !state
            .profiles
            .official_refresh_due(id, soon, &json!({"lastAttemptAt":soon-5000}))
            .await
    );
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
    let stats = ops
        .statistics(crate::operations::StatsQuery {
            page_size: Some(100),
            ..Default::default()
        })
        .unwrap();
    let rows = stats["records"].as_array().unwrap();
    assert!(rows.iter().any(|r| r["action"] == "responses"
        && r["reasoningEffort"] == "medium"
        && r["upstreamTransport"] == "sse"));
    assert_eq!(
        rows.iter()
            .filter(|r| r["errorCode"] == "UPSTREAM_POLICY_CAPACITY"
                && r["inputTokens"] == 7
                && r["outputTokens"] == 3
                && r["status"] == "failed")
            .count(),
        2
    );
    assert!(
        rows.iter()
            .any(|r| r["errorCode"] == "UPSTREAM_CONTEXT_LENGTH_EXCEEDED")
    );
    assert!(!stats.to_string().contains("sensitive diagnostic"));
    assert_eq!(
        rows.iter()
            .filter(|r| r["errorCode"] == "UPSTREAM_PREVIOUS_RESPONSE_NOT_FOUND")
            .count(),
        1
    );
    for action in ["web.search", "images.generations"] {
        assert!(rows.iter().any(|r| r["action"] == action
            && r["upstreamTransport"] == "http"
            && r["directReason"] == "账户使用 B 方案直连上游"));
    }
    assert!(
        rows.iter().any(|r| r["upstreamTransport"] == "sse"
            && r["outputTokens"] == 1
            && r["firstDeltaMs"].as_u64().is_some_and(|ms| ms >= 50)),
        "model timing must include waiting for HTTP response headers"
    );
    // The WS fixture returns only completed messages / tool calls, without deltas.
    let ws_items: Vec<_> = rows
        .iter()
        .filter(|r| r["upstreamTransport"] == "ws" && r["outputTokens"] == 1)
        .collect();
    assert!(!ws_items.is_empty());
    for row in ws_items {
        assert!(row["firstDeltaMs"].as_u64().unwrap() <= row["firstResponseMs"].as_u64().unwrap());
    }
    assert_eq!(
        rows.iter()
            .filter(|r| r["inputTokens"] == 12 && r["outputTokens"] == 5)
            .count(),
        3,
        "expected combined Lite WS, standard WS and SSE totals"
    );
    assert!(
        rows.iter()
            .any(|r| r["status"] == "failed" && r["inputTokens"] == 5 && r["outputTokens"] == 2),
        "first sample must still be charged on disconnect"
    );
    assert_eq!(
        rows.iter()
            .filter(|r| r["upstreamTransport"] == "sse" && r["action"] == "images.generations")
            .count(),
        1
    );
    assert_eq!(
        rows.iter()
            .filter(|r| r["upstreamTransport"] == "sse"
                && r["action"] != "images.generations"
                && r["directReason"] != prediction::REASON)
            .count(),
        9
    );
    assert_eq!(rows.iter().filter(|r| r["outputTokens"] == 1).count(), 8);
    assert_eq!(
        rows.iter()
            .filter(|r| r["upstreamTransport"] == "ws" && r["directReason"] != prediction::REASON)
            .count(),
        15 + compact_trials * 2
    );
    if compact_trials > 0 {
        let compact: Vec<_> = rows
            .iter()
            .filter(|r| r["action"] == "responses.compact" && r["upstreamTransport"] == "ws")
            .collect();
        assert_eq!(compact.len(), 2);
        assert!(
            compact
                .iter()
                .any(|r| r["inputTokens"] == 340003 && r["cachedInputTokens"] == 339968)
        );
        assert!(compact.iter().any(|r| r["status"] == "failed"));
    }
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
                    assert_eq!(input[0]["content"][1]["audio_url"], WAV);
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
                assert_eq!(input[0]["output"][0]["image_url"], FRAME);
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
                socket
                    .send(Message::Text(
                        json!({"type":"error","status_code":429,
                    "error":{"code":"previous_response_not_found","message":"private-cursor",
                    "headers":{"Retry-After":7,"Authorization":"private-credential"}}})
                        .to_string()
                        .into(),
                    ))
                    .await
                    .unwrap();
                // Keep the transport open. The relay must discard this cursor.
                continue;
            }
            6 => {
                assert_eq!(connection, 9);
                assert!(body.get("previous_response_id").is_none());
                assert_eq!(input.len(), 7, "the rejected prompt must not enter history");
                assert_eq!(input[6]["content"][0]["text"], "explicit next request");
                return; // unknown outcome, no retries
            }
            7 => {
                socket.send(Message::Text(json!({"type":"response.created","response":{"id":"ws_6","status":"in_progress","output":[]}}).to_string().into())).await.unwrap();
                let Some(Ok(Message::Text(command))) = socket.recv().await else {
                    panic!("missing interrupt");
                };
                assert_eq!(
                    serde_json::from_str::<Value>(&command).unwrap(),
                    json!({"type":"response.interrupt","response_id":"ws_6","mode":"discard_partial_items"})
                );
                for event in [
                    json!({"type":"response.incomplete","response":{"id":"ws_6","status":"incomplete","output":[]}}),
                    json!({"type":"response.interrupt.accepted","response_id":"ws_6"}),
                ] {
                    socket
                        .send(Message::Text(event.to_string().into()))
                        .await
                        .unwrap();
                }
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
    for n in 0..if upstream_ws { 5 } else { 1 } {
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
                frame["input"] = json!([{"type":"function_call_output","call_id":"call_ws","output":[{"type":"input_image","image_url":FRAME}]}]);
            }
            if n >= 2 {
                frame["instructions"] = json!("changed");
            }
            if n == 4 {
                frame["previous_response_id"] = json!("ws_4");
                frame["input"][0]["content"][0]["text"] = json!("explicit next request");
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
                    if n == 3 {
                        assert_eq!(event["status"], 409, "{event}");
                        assert_eq!(event["error"]["code"], "previous_response_not_found");
                        assert_eq!(event["headers"]["Retry-After"], "7");
                    } else {
                        assert_eq!(n, 4, "{event}");
                        assert_eq!(event["error"]["code"], "UPSTREAM_CONNECTION_FAILED");
                    }
                    break;
                }
                _ => (),
            }
        }
    }
    if upstream_ws {
        socket
            .send(Message::Text(
                json!({"type":"response.create","model":"test-model","input":"interrupt me"})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        let mut ack = false;
        let mut terminal = false;
        while !ack || !terminal {
            let msg = socket.next().await.unwrap().unwrap();
            let v: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
            match v["type"].as_str().unwrap(){
              "response.created"=>socket.send(Message::Text(json!({"type":"response.interrupt","response_id":v["response"]["id"],"mode":"discard_partial_items"}).to_string().into())).await.unwrap(),
              "response.interrupt.accepted"=>ack=true,
              "response.incomplete"=>terminal=true,
              _=>panic!("unexpected interrupt event: {v}")
            }
        }
    }
    socket.close(None).await.unwrap();
    task.abort();
}

struct MockSse(&'static str, Option<&'static str>);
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
        // The Codex gateway can return a 200 stream without Content-Type.
        if let Some(meter) = self.1 {
            headers.insert("x-codex-active-limit", HeaderValue::from_static(meter));
        }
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

#[tokio::test]
async fn untyped_responses_require_a_matching_sse_terminal() {
    let request = Request::parse(json!({"model":"test-model","input":"hi"})).unwrap();
    for (payload, valid) in [
        (
            ": keepalive\r\n\r\ndata: {}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\"}}\n\n",
            true,
        ),
        ("<html>gateway error</html>", false),
        (
            r#"{"type":"response.completed","response":{"id":"r"}}"#,
            false,
        ),
        ("data: [DONE]\n\n", false),
        (
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"a\"}}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"b\"}}\n\n",
            false,
        ),
    ] {
        let (tx, mut rx) = mpsc::channel(4);
        let mut observed = None;
        let req = codex_client::Request::new(Method::POST, ENDPOINT.into());
        let result = stream(&MockSse(payload, None), req, &request, &tx, &mut observed).await;
        if valid {
            result.unwrap();
            assert_eq!(observed.unwrap().outcome, "completed");
            assert_eq!(rx.try_recv().unwrap()["type"], "response.completed");
        } else {
            assert_eq!(result.unwrap_err().code, "UPSTREAM_INVALID_RESPONSE");
            assert!(observed.is_none());
        }
    }
}

#[tokio::test]
async fn quota_scope_survives_http_stream_setup_without_exposing_meter_headers() {
    let request = Request::parse(json!({"model":"test-model","input":"hi"})).unwrap();
    let payload = "data: {\"type\":\"response.failed\",\"response\":{\"id\":\"resp_test\",\"error\":{\"type\":\"usage_limit_reached\"}}}\n\n";
    for (meter, expected) in [
        (Some("codex_other"), "UPSTREAM_SCOPED_QUOTA_EXHAUSTED"),
        (None, "UPSTREAM_QUOTA_EXHAUSTED"),
    ] {
        let (tx, mut rx) = mpsc::channel(1);
        let req = codex_client::Request::new(Method::POST, ENDPOINT.into());
        let err = stream(&MockSse(payload, meter), req, &request, &tx, &mut None)
            .await
            .unwrap_err();
        assert_eq!(err.code, expected);
        assert!(!err.message.contains("codex_other"));
        assert!(rx.try_recv().is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn truncated_stream_fails_and_blocked_terminal_still_records_usage() {
    let req = || codex_client::Request::new(Method::POST, ENDPOINT.into());
    let mut observed = None;
    let (tx, mut rx) = mpsc::channel(1);
    let request = Request::parse(json!({"model":"test-model","input":"hi"})).unwrap();
    let truncated = MockSse("data: {\"type\":\"response.created\"}\n\n", None);
    let error = stream(&truncated, req(), &request, &tx, &mut observed)
        .await
        .unwrap_err();
    assert_eq!(error.code, "UPSTREAM_INVALID_RESPONSE");
    assert!(observed.is_none());
    let terminal = MockSse(
        concat!(
            r#"data: {"type":"response.incomplete","response":{"id":"resp_1","usage":{"input_tokens":1,"output_tokens":2,"total_tokens":3}}}"#,
            "\n\n"
        ),
        None,
    );
    let error = stream(&terminal, req(), &request, &tx, &mut observed)
        .await
        .unwrap_err();
    assert_eq!(error.code, "STREAM_BACKPRESSURE");
    assert_eq!(observed.take().unwrap().usage.unwrap().total_tokens, 3);
    assert_eq!(rx.recv().await.unwrap()["type"], "response.created");
    stream(&terminal, req(), &request, &tx, &mut observed)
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
                        &mut identity::Turn::fresh(Uuid::new_v4()),
                        false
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
fn timing_ignores_empty_events_and_keeps_the_first_sample() {
    let request = Request::parse(json!({"model":"m","input":"hi"})).unwrap();
    let mut events = Events::new(&request);
    events.submitted();
    let start = events.started.unwrap();
    let mut observed = None;
    for mut event in [
        json!({"type":"response.created","response":{"id":"r"}}),
        json!({"type":"response.in_progress"}),
        json!({"type":"response.output_item.added","item":{"type":"reasoning"}}),
        json!({"type":"response.output_text.delta","delta":""}),
        json!({"type":"response.reasoning_text.delta","delta":null}),
        json!({"type":"response.function_call_arguments.delta","delta":{}}),
        json!({"type":"response.metadata.delta","delta":"ignored"}),
        json!({"type":"response.image_generation_call.partial_image","partial_image_b64":"!!!"}),
        json!({"type":"response.output_item.done","item":{"type":"reasoning","summary":[],"encrypted_content":"opaque"}}),
        json!({"type":"response.output_item.done","item":{"type":"function_call","status":"in_progress"}}),
        json!({"type":"response.completed","response":{"id":"r","usage":{"output_tokens":42}}}),
    ] {
        events.observe(&mut event, &mut observed).unwrap();
    }
    let empty = observed.take().unwrap();
    assert_eq!(empty.first_delta_at, None);
    assert_eq!(empty.model_first_response_ms(), None);

    for mut event in [
        json!({"type":"response.output_text.delta","delta":" "}),
        json!({"type":"response.reasoning_text.delta","delta":"x"}),
        json!({"type":"response.reasoning_summary_text.delta","delta":"x"}),
        json!({"type":"response.function_call_arguments.delta","delta":"{"}),
        json!({"type":"response.custom_tool_call_input.delta","delta":"x"}),
        json!({"type":"response.image_generation_call.partial_image","partial_image_b64":FRAME.split_once(',').unwrap().1}),
        json!({"type":"response.output_text.done","text":"reply"}),
        json!({"type":"response.output_item.done","item":{"type":"function_call","name":"lookup","call_id":"c","arguments":"{}"}}),
    ] {
        let mut events = Events::new(&request);
        events.started = Some(start - 10);
        events.observe(&mut event, &mut observed).unwrap();
        assert!(events.first.unwrap() >= start, "{event}");
        assert!(events.first_model_activity.unwrap() <= events.first.unwrap());
        // A later steer must not replace either endpoint of the original timing.
        events.first_model_activity = Some(start - 5);
        events.first = Some(start - 2);
        events.submitted();
        let mut terminal = json!({"type":"response.completed","response":{"id":"r","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"later"}]}]}});
        events.observe(&mut terminal, &mut observed).unwrap();
        let summary = observed.take().unwrap();
        assert_eq!(summary.model_first_response_ms(), Some(5));
        assert_eq!(summary.first_delta_at, Some(start - 2));
    }
}

#[test]
fn response_service_tier_comes_from_the_terminal_event() {
    let request = Request::parse(json!({"model":"m","input":"hi","service_tier":"fast"})).unwrap();
    for kind in ["response.completed", "response.incomplete"] {
        for tier in [Some("priority"), Some("default"), None] {
            let mut events = Events::new(&request);
            let mut observed = None;
            let mut created =
                json!({"type":"response.created","response":{"id":"r","service_tier":"priority"}});
            events.observe(&mut created, &mut observed).unwrap();
            assert!(observed.is_none());
            let mut terminal = json!({"type":kind,"response":{"id":"r"}});
            if let Some(value) = tier {
                terminal["response"]["service_tier"] = json!(value);
            }
            events.observe(&mut terminal, &mut observed).unwrap();
            assert_eq!(observed.unwrap().response_service_tier.as_deref(), tier);
        }
    }
}

#[test]
fn terminal_only_output_requires_real_content() {
    let request = Request::parse(json!({"model":"m","input":"hi"})).unwrap();
    for (item, expected) in [
        (
            json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}),
            true,
        ),
        (
            json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":""}]}),
            false,
        ),
        (
            json!({"type":"reasoning","summary":[{"type":"summary_text","text":"summary"}]}),
            true,
        ),
        (
            json!({"type":"custom_tool_call","name":"exec","input":"test","call_id":"c"}),
            true,
        ),
        (
            json!({"type":"function_call_output","call_id":"c","output":"reply"}),
            false,
        ),
        (
            json!({"type":"image_generation_call","status":"completed","result":FRAME.split_once(',').unwrap().1}),
            true,
        ),
    ] {
        let mut events = Events::new(&request);
        events.submitted();
        let mut terminal =
            json!({"type":"response.completed","response":{"id":"r","output":[item]}});
        let mut observed = None;
        events.observe(&mut terminal, &mut observed).unwrap();
        assert_eq!(
            observed.unwrap().model_first_response_ms().is_some(),
            expected,
            "{item}"
        );
    }
}

#[test]
fn discard_private_metadata_and_reject_mixed_responses() {
    let request = Request::parse(json!({"model":"m","input":"hi"})).unwrap();
    let mut events = Events::new(&request);
    let mut usage = None;
    let mut metadata =
        json!({"type":"codex.response.metadata","headers":{"x-private":"sensitive"}});
    assert!(!events.observe(&mut metadata, &mut usage).unwrap());
    let mut created = json!({"type":"response.created","response":{"id":"a","headers":{},"client_metadata":{"id":"private"},"prompt_cache_key":"private"},"headers":{},"client_metadata":{"id":"private"}});
    assert!(events.observe(&mut created, &mut usage).unwrap());
    assert!(created.get("headers").is_none() && created["response"].get("headers").is_none());
    let mut different = json!({"type":"response.completed","response":{"id":"b"}});
    assert!(events.observe(&mut different, &mut usage).is_err());
    assert!(!created.to_string().contains("private"));
    assert!(usage.is_none());
}

#[tokio::test]
async fn websocket_uses_account_route_without_inheriting_process_proxy() {
    use crate::app_server_proxy::{ProxyConfig, ProxyMode};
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
        assert_eq!(proxy.official_proxy(), Some(url));
    }
    let proxy = ProxyConfig {
        mode: ProxyMode::Direct,
        url: String::new(),
    }
    .resolved()
    .await
    .unwrap();
    assert_eq!(proxy.official_proxy(), None);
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
    let choose = |i: usize| selected(profiles, &jobs[i], ops, &request, &request.input);
    assert!(choose(0).await.unwrap().is_none() && choose(1).await.unwrap().is_none());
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
    assert!(choose(0).await.unwrap().is_none());
    let dispatched = choose(1).await.unwrap().unwrap();
    config.revision = 1;
    config.account_ids = vec![jobs[0].account];
    config.user_agent = Some("Client/2".into());
    profiles
        .transport_settings(Some(config.clone()))
        .await
        .unwrap();
    assert!(choose(0).await.unwrap().is_some() && choose(1).await.unwrap().is_none());
    assert_eq!(
        user_agent::get(profiles, &dispatched).await.unwrap(),
        "Client/1"
    );
    config.revision = 2;
    config.enabled = false;
    profiles.transport_settings(Some(config)).await.unwrap();
    assert!(choose(0).await.unwrap().is_none() && choose(1).await.unwrap().is_none());
}

struct TimedSse {
    headers: u64,
    delay: u64,
    pieces: &'static [&'static str],
}
impl HttpTransport for TimedSse {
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
        tokio::time::sleep(Duration::from_secs(self.headers)).await;
        let delay = self.delay;
        let bytes = futures_util::stream::iter(self.pieces.iter().copied())
            .then(move |part| async move {
                tokio::time::sleep(Duration::from_secs(delay)).await;
                Ok(Bytes::from_static(part.as_bytes()))
            })
            .chain(futures_util::stream::pending());
        let mut headers = HeaderMap::new();
        headers.insert(
            "content-type",
            HeaderValue::from_static("text/event-stream"),
        );
        Ok(codex_client::StreamResponse {
            status: StatusCode::OK,
            headers,
            bytes: Box::pin(bytes),
        })
    }
}

#[tokio::test(start_paused = true)]
async fn submission_deadline_includes_headers_and_ignores_heartbeats_but_allows_long_output() {
    const DELTA: &str = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"a\"}\n\n";
    const DONE: &str =
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"output\":[]}}\n\n";
    const META: &str = "data: {\"type\":\"response.metadata\"}\n\n";
    let request = Request::parse(json!({"model":"test-model","input":"hello"})).unwrap();
    for (fixture, elapsed) in [
        (
            TimedSse {
                headers: 350,
                delay: 0,
                pieces: &[],
            },
            300,
        ),
        (
            TimedSse {
                headers: 240,
                delay: 90,
                pieces: &[DONE],
            },
            300,
        ),
        (
            TimedSse {
                headers: 100,
                delay: 0,
                pieces: &[],
            },
            300,
        ),
        (
            TimedSse {
                headers: 0,
                delay: 90,
                pieces: &[":ping\n\n", META, ":ping\n\n", DONE],
            },
            300,
        ),
        (
            TimedSse {
                headers: 0,
                delay: 100,
                pieces: &[DELTA, META, ":ping\n\n"],
            },
            400,
        ),
        (
            TimedSse {
                headers: 0,
                delay: 180,
                pieces: &[DELTA, DELTA, DONE],
            },
            540,
        ),
        (
            TimedSse {
                headers: 0,
                delay: 200,
                pieces: &[
                    "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"reasoning\"}}\n\n",
                    META,
                    ": ping\n\n",
                    META,
                    ": ping\n\n",
                    DONE,
                ],
            },
            1200,
        ),
    ] {
        let (tx, _rx) = mpsc::channel(8);
        let mut observed = None;
        let start = tokio::time::Instant::now();
        let r = stream(
            &fixture,
            codex_client::Request::new(Method::POST, ENDPOINT.into()),
            &request,
            &tx,
            &mut observed,
        )
        .await;
        assert_eq!(start.elapsed().as_secs(), elapsed);
        if matches!(elapsed, 540 | 1200) {
            r.unwrap();
            assert!(observed.is_some());
        } else {
            assert_eq!(r.unwrap_err().code, "UPSTREAM_TIMEOUT");
            assert!(observed.is_none());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn error_frames_extract_advice_before_scrubbing_and_keep_the_http_clock() {
    let req = Request::parse(json!({"model":"test-model","input":"x"})).unwrap();
    let mut events = Events::new(&req);
    let mut event = json!({"type":"error","status_code":429,"headers":{"retry-after":"25","secret":"private"},
        "error":{"headers":{"retry-after":"4"},"message":"private"}});
    let error = events.observe(&mut event, &mut None).unwrap_err();
    assert_eq!(error.retry_seconds(), Some(4));
    assert!(event["headers"].is_null());
    assert!(!error.message.contains("private"));
    events.siwc = true;
    let mut limited = json!({"type":"response.failed","response":{"error":{
        "code":"subscription_sharing_usage_limit_exceeded", "headers":{"Retry-After":23}}}});
    let limit = events.observe(&mut limited, &mut None).unwrap_err();
    assert_eq!(limit.code, "UPSTREAM_RATE_LIMITED");
    assert_eq!(limit.retry_seconds(), Some(23));
    let mut headers = HeaderMap::new();
    headers.insert("retry-after", HeaderValue::from_static("25"));
    let deadline = codex_http_client::RetryAfter::from_headers(&headers);
    tokio::time::advance(Duration::from_secs(18)).await;
    let failure = upstream_error(TransportError::Http {
        status: StatusCode::TOO_MANY_REQUESTS,
        headers: Some(headers),
        retry_after: deadline,
        body: Some("private".into()),
        url: None,
    });
    assert_eq!(failure.retry_seconds(), Some(7));
}

#[tokio::test(start_paused = true)]
async fn tool_followup_detects_done_without_waiting_for_http_close() {
    let request = Request::parse(json!({"model":"test-model","input":[
        {"role":"user","content":"run tool"},
        {"type":"function_call","name":"echo","call_id":"call","arguments":"{}"},
        {"type":"function_call_output","call_id":"call","output":"ok"}
    ]}))
    .unwrap();
    const START: &str = "data: {\"type\":\"response.created\",\"response\":{\"id\":\"r\"}}\n\n";
    const MARKER: &str = "data: [DO";
    const END: &str = "NE]\r\n\r\n";
    const COMPLETE: &str = "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"status\":\"completed\",\"output\":[]}}\n\ndata: [DONE]\n\n";
    const ERROR: &str =
        "data: {\"error\":{\"code\":\"context_length_exceeded\",\"message\":\"SECRET\"}}\n\n";
    for (pieces, expected) in [
        (
            &[START, MARKER, END] as &'static [&str],
            Some("UPSTREAM_INVALID_RESPONSE"),
        ),
        (&[START, ERROR], Some("UPSTREAM_CONTEXT_LENGTH_EXCEEDED")),
        (&[START, COMPLETE], None),
    ] {
        let (tx, mut rx) = mpsc::channel(8);
        let mut observed = None;
        let fixture = TimedSse {
            headers: 0,
            delay: 1,
            pieces,
        };
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            stream(
                &fixture,
                codex_client::Request::new(Method::POST, ENDPOINT.into()),
                &request,
                &tx,
                &mut observed,
            ),
        )
        .await
        .expect("must not wait for EOF or the full idle timeout");
        assert_eq!(result.as_ref().err().map(|e| e.code.as_str()), expected);
        assert_eq!(observed.is_some(), expected.is_none());
        assert_eq!(rx.recv().await.unwrap()["type"], "response.created");
        if expected.is_none() {
            assert_eq!(rx.recv().await.unwrap()["type"], "response.completed");
        } else {
            assert!(!result.unwrap_err().message.contains("SECRET"));
        }
        assert!(rx.try_recv().is_err());
    }
}

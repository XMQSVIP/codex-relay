use super::*;

#[tokio::test]
async fn idle_ping_is_answered_before_a_continuation_and_earlier_ids_still_work() {
    let f = Fixture::new("ws-first").await;
    let (status, first) = f
        .json(
            "/v1/responses",
            json!({"model":"test-model","input":"ping-between-turns","store":false}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        f.upstream.idle_pong.notified(),
    )
    .await
    .expect("no Pong during idle");
    for i in 1..=2 {
        let (status, next) = f
            .json(
                "/v1/responses",
                json!({"model":"test-model","input":"next","previous_response_id":first["id"]}),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(next["id"], format!("ws_{i}"));
    }
    assert_eq!(f.upstream.sockets.load(Ordering::SeqCst), 1);
    assert_eq!(f.upstream.ids.load(Ordering::SeqCst), 3);
    assert_eq!(f.state.operations.snapshot()["active"], 0);
}

#[tokio::test]
async fn reused_socket_does_not_deliver_or_settle_the_previous_turn_twice() {
    for first in [
        "normal",
        "duplicate-terminal",
        "late-terminal",
        "late-error",
    ] {
        let f = Fixture::new("ws-first").await;
        let (status, previous) = f
            .json("/v1/responses", json!({"model":"test-model","input":first}))
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(previous["id"], "ws_0");
        let (status, next) = tokio::time::timeout(std::time::Duration::from_secs(3),
            f.json("/v1/responses", json!({"model":"test-model","previous_response_id":previous["id"],"input":"next-answer"}))
        ).await.unwrap();
        assert_eq!(status, StatusCode::OK, "{first}: {next}");
        assert_eq!(next["id"], "ws_1", "{first}");
        assert_eq!(next["output"][0]["content"][0]["text"], "second reply");
        let stats = f.state.operations.statistics(Default::default()).unwrap();
        assert_eq!(stats["summary"]["inferenceSucceeded"], 2);
        assert_eq!(stats["summary"]["totalTokens"], 8);
        let snapshot = f.state.operations.snapshot();
        assert_eq!(snapshot["active"], 0);
        assert_eq!(snapshot["accounts"][0]["health"]["state"], "available");
        assert_eq!(f.upstream.sockets.load(Ordering::SeqCst), 1);
        assert_eq!(
            f.upstream
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(p, _, _)| p == "ws")
                .count(),
            2
        );
    }
}

#[tokio::test]
async fn websocket_preference_reuses_connection_and_only_falls_back_on_unsupported_handshake() {
    let f = Fixture::new("ws-first").await;
    let (s, v) = f
        .json(
            "/v1/responses",
            json!({"model":"test-model","input":"x","store":false}),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["vendor"], 7);
    let (s, v) = f
        .json(
            "/v1/responses",
            json!({"model":"test-model","input":"next","previous_response_id":v["id"]}),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["vendor"], 7);
    assert_eq!(f.upstream.sockets.load(Ordering::SeqCst), 1);
    f.upstream.ws_status.store(404, Ordering::SeqCst);
    let calls = f.upstream.calls.lock().unwrap().len();
    for turn in 1..=8 {
        let (s, v) = f
            .json(
                "/v1/responses",
                json!({"model":"test-model","input":"fallback"}),
            )
            .await;
        assert_eq!(s, StatusCode::OK, "fallback {turn}: {v}");
        assert_eq!(v["upstream_extension"]["kept"], true);
        assert_eq!(f.upstream.calls.lock().unwrap().len(), calls + turn);
    }
    f.upstream.ws_status.store(401, Ordering::SeqCst);
    let count = f.upstream.calls.lock().unwrap().len();
    let r = f
        .request(
            "POST",
            "/v1/responses",
            json!({"model":"test-model","input":"auth"}).to_string(),
            "application/json",
        )
        .await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let _ = to_bytes(r.into_body(), 4096).await.unwrap();
    assert_eq!(f.upstream.calls.lock().unwrap().len(), count);
}

#[tokio::test]
async fn moving_account_during_handshake_finishes_once_under_the_original_group() {
    for status in [0, 404] {
        let f = Fixture::new("ws-first").await;
        let gate = Arc::new(HandshakeGate::default());
        *f.upstream.ws_handshake.lock().unwrap() = Some(gate.clone());
        f.upstream.ws_status.store(status, Ordering::SeqCst);
        let body = json!({"model":"test-model","input":"x"});
        let pending = f.json("/v1/responses", body.clone());
        tokio::pin!(pending);
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            tokio::select! {
                _ = gate.entered.notified() => {},
                _ = &mut pending => panic!("request must wait for the handshake"),
            }
        })
        .await
        .unwrap();
        let (created, group) = f
            .admin(
                "/api/groups",
                json!({
                    "name":"target","revision":f.revision(),"enabled":true
                }),
            )
            .await;
        assert_eq!(created, StatusCode::CREATED);
        let (saved, snapshot) = f.admin(&format!("/api/accounts/{}/policy", f.account), json!({
            "revision":f.revision(),"groupIds":[group["id"]],"enabled":true,"maxConcurrency":2
        })).await;
        assert_eq!(saved, StatusCode::OK);
        assert_eq!(snapshot["groups"][0]["memberCount"], 0);
        assert_eq!(snapshot["groups"][0]["active"], 1);
        gate.resume.notify_one();
        let (result, response) = tokio::time::timeout(std::time::Duration::from_secs(3), pending)
            .await
            .unwrap();
        assert_eq!(result, StatusCode::OK, "{response}");
        assert_eq!(response["status"], "completed");
        let ops = &f.state.operations;
        let query: StatsQuery = serde_json::from_value(json!({
            "groupId": DEFAULT_GROUP, "kind":"inference"
        }))
        .unwrap();
        let stats = ops.statistics(query).unwrap();
        assert_eq!(stats["summary"]["succeeded"], 1);
        assert_eq!(
            stats["summary"]["totalTokens"],
            if status == 0 { 2 } else { 6 }
        );
        assert_eq!(ops.snapshot()["active"], 0);
        *f.upstream.ws_handshake.lock().unwrap() = None;
        let (next, _) = f.json("/v1/responses", body.clone()).await;
        assert!(!next.is_success());
        assert_eq!(
            f.upstream
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(path, _, _)| path == "ws" || path.ends_with("/responses"))
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn revocation_during_handshake_prevents_websocket_submission_and_http_fallback() {
    use codex_relay::operations::ApiKeyUpdate;
    for status in [0, 404] {
        let f = Fixture::new("ws-first").await;
        let gate = Arc::new(HandshakeGate::default());
        *f.upstream.ws_handshake.lock().unwrap() = Some(gate.clone());
        f.upstream.ws_status.store(status, Ordering::SeqCst);
        let access = f.state.operations.authenticate_api_key(&f.key).unwrap();
        let pending = f.request(
            "POST",
            "/v1/responses",
            json!({"model":"test-model","input":"x"}).to_string(),
            "application/json",
        );
        tokio::pin!(pending);
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            tokio::select! {
                _ = gate.entered.notified() => {},
                _ = &mut pending => panic!("request must wait for the handshake"),
            }
        })
        .await
        .unwrap();
        f.state
            .operations
            .update_api_key(
                access.key_id,
                ApiKeyUpdate {
                    revision: 1,
                    state: Some("revoked".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        gate.resume.notify_one();
        let response = tokio::time::timeout(std::time::Duration::from_secs(3), pending)
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "handshake={status}"
        );
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body["error"]["code"], "INVALID_API_KEY");
        assert_eq!(f.state.operations.snapshot()["active"], 0);
        assert!(
            !f.upstream
                .calls
                .lock()
                .unwrap()
                .iter()
                .any(|(path, _, _)| path == "ws" || path.ends_with("/responses")),
            "revoked requests must not reach either model transport"
        );
    }
}

#[tokio::test]
async fn websocket_disconnect_is_never_replayed_and_releases_capacity() {
    let f = Fixture::new("ws-first").await;
    let r = f
        .request(
            "POST",
            "/v1/responses",
            json!({"model":"disconnect","input":[
                {"type":"compaction","encrypted_content":"orphaned-history"},
                {"role":"user","content":"one attempt"}
            ],"stream":true})
            .to_string(),
            "application/json",
        )
        .await;
    assert!(to_bytes(r.into_body(), 4096).await.is_err());
    let records = f.state.operations.statistics(Default::default()).unwrap();
    assert_eq!(records["records"][0]["clientTransport"], "sse");
    assert_eq!(records["records"][0]["upstreamTransport"], "ws");
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while f.state.operations.snapshot()["active"] != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.state.responses.snapshot()["count"], 0);
    let calls = f.upstream.calls.lock().unwrap();
    assert_eq!(calls.iter().filter(|(path, _, _)| path == "ws").count(), 1);
    assert!(
        !calls
            .iter()
            .any(|(path, _, _)| path.ends_with("/responses"))
    );
}

#[tokio::test]
async fn downstream_websocket_bridges_both_upstream_transports() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    for transport in ["http-sse", "ws-first"] {
        let f = Fixture::new(transport).await;
        *f.upstream.response_content_type.lock().unwrap() =
            Some("Text/Event-Stream; charset=utf-8".into());
        *f.upstream.sse_layout.lock().unwrap() = Some(("\r".into(), "\r".into()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/v1/responses", listener.local_addr().unwrap());
        let app = f.app.clone();
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut request = url.into_client_request().unwrap();
        request
            .headers_mut()
            .insert("host", "127.0.0.1:4317".parse().unwrap());
        request.headers_mut().insert(
            "authorization",
            format!("Bearer {}", f.key).parse().unwrap(),
        );
        let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
        let policy = json!([{"type":"compaction","compact_threshold":200000}]);
        f.state
            .operations
            .set_model_mappings(
                f.revision(),
                serde_json::from_value(json!([{"source":"ws-alias","target":"test-model"}]))
                    .unwrap(),
            )
            .unwrap();
        socket.send(tokio_tungstenite::tungstenite::Message::Text(json!({"type":"response.create","stream_id":"main","model":"ws-alias","input":"pretty-crlf","vendor":true,"context_management":policy}).to_string().into())).await.unwrap();
        let mut compact_item = None;
        let response = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while let Some(Ok(message)) = socket.next().await {
                if let Ok(text) = message.to_text() {
                    let value: Value = serde_json::from_str(text).unwrap();
                    assert_ne!(value["type"], "error", "{value}");
                    if value["type"] == "response.output_item.done" {
                        compact_item = Some(value["item"].clone());
                    }
                    if value["type"] == "response.completed" {
                        return value;
                    }
                }
            }
            panic!("socket ended");
        })
        .await
        .unwrap();
        assert_eq!(response["stream_id"], "main");
        let records = f.state.operations.statistics(Default::default()).unwrap();
        let row = &records["records"][0];
        assert_eq!(row["originalModel"], "ws-alias");
        assert_eq!(row["model"], "test-model");
        assert_eq!(row["endpoint"], "/v1/responses");
        assert_eq!(row["clientTransport"], "ws");
        assert_eq!(
            row["upstreamTransport"],
            if transport == "ws-first" { "ws" } else { "sse" }
        );
        let compact_item = compact_item.unwrap();
        assert_eq!(compact_item["type"], "compaction");
        assert_eq!(compact_item["vendor_compaction"]["kept"], true);
        assert_eq!(response["response"]["output"][0], compact_item);
        let captured: Value =
            serde_json::from_slice(&f.upstream.calls.lock().unwrap().last().unwrap().2).unwrap();
        assert_eq!(captured["context_management"], policy);
        socket.close(None).await.unwrap();
        task.abort();
    }
}

#[tokio::test]
async fn downstream_websocket_releases_the_lane_on_each_terminal_even_when_sse_stays_open() {
    use futures_util::{SinkExt, StreamExt};
    use std::time::Duration;
    use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};
    let f = Fixture::new("http-sse").await;
    f.upstream.sse_keep_open.store(true, Ordering::SeqCst);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/v1/responses", listener.local_addr().unwrap());
    let app = f.app.clone();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut request = url.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("host", "127.0.0.1:4317".parse().unwrap());
    request.headers_mut().insert(
        "authorization",
        format!("Bearer {}", f.key).parse().unwrap(),
    );
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    for (index, (status, expected, outcome)) in [
        ("completed", "response.completed", "succeeded"),
        ("incomplete", "response.incomplete", "failed"),
        ("failed", "response.failed", "failed"),
        ("cancelled", "error", "cancelled"),
        ("completed", "response.completed", "succeeded"),
    ]
    .into_iter()
    .enumerate()
    {
        *f.upstream.sse_status.lock().unwrap() = Some(status.into());
        let model = format!("lane-{index}");
        socket.send(Message::Text(json!({"type":"response.create","stream_id":"main","model":model,"input":"one call"}).to_string().into())).await.unwrap();
        let event = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let msg = socket.next().await.unwrap().unwrap();
                let event: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                if event["type"] == expected || event["type"] == "error" {
                    break event;
                }
            }
        })
        .await
        .expect("the same stream_id must accept the next turn");
        assert_eq!(event["type"], expected, "{event}");
        assert_eq!(event["stream_id"], "main");
        if status == "cancelled" {
            assert_eq!(event["status"], 409);
            assert_eq!(event["error"]["code"], "REQUEST_CANCELLED");
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            while f.state.operations.snapshot()["active"] != 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("received a terminal but the upstream kept the slot");
        let stats = f.state.operations.statistics(Default::default()).unwrap();
        let row = stats["records"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["model"] == model)
            .unwrap();
        assert_eq!(row["status"], outcome, "{row}");
        assert_eq!(row["inputTokens"], 4);
        assert_eq!(
            f.upstream
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(path, _, _)| path.ends_with("/responses"))
                .count(),
            index + 1
        );
    }
    socket.close(None).await.unwrap();
    server.abort();
}

#[tokio::test]
async fn downstream_websocket_preserves_json_response_outcomes_and_rejects_invalid_bodies() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let f = Fixture::new("http-sse").await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/v1/responses", listener.local_addr().unwrap());
    let app = f.app.clone();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut request = url.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("host", "127.0.0.1:4317".parse().unwrap());
    request.headers_mut().insert(
        "authorization",
        format!("Bearer {}", f.key).parse().unwrap(),
    );
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    let cases = [
        (json!({"id":"json_failed","status":"failed","output":[],"error":{"code":"vendor_failure","message":"failed"},"usage":{"input_tokens":4,"output_tokens":2,"total_tokens":6}}).to_string(), "response.failed", Some("UPSTREAM_REQUEST_FAILED")),
        (json!({"id":"json_incomplete","status":"incomplete","output":[],"incomplete_details":{"reason":"max_output_tokens"}}).to_string(), "response.incomplete", Some("UPSTREAM_INCOMPLETE")),
        (json!({"error":{"code":"vendor_error","message":"rejected"}}).to_string(), "error", Some("UPSTREAM_REQUEST_FAILED")),
        ("not json".into(), "error", Some("UPSTREAM_INVALID_RESPONSE")),
        ("[]".into(), "error", Some("UPSTREAM_INVALID_RESPONSE")),
        (json!({"id":"missing_status","output":[]}).to_string(), "error", Some("UPSTREAM_INVALID_RESPONSE")),
        (json!({"id":"foreground_queued","status":"queued","output":[]}).to_string(), "error", Some("UPSTREAM_INVALID_RESPONSE")),
        (json!({"id":"foreground_progress","status":"in_progress","output":[]}).to_string(), "error", Some("UPSTREAM_INVALID_RESPONSE")),
        (json!({"id":"json_cancelled","status":"cancelled","output":[]}).to_string(), "error", Some("REQUEST_CANCELLED")),
        (json!({"id":"json_completed","status":"completed","output":[]}).to_string(), "response.completed", None),
        (json!({"id":"json_queued","status":"queued","output":[]}).to_string(), "response.queued", None),
        (json!({"id":"json_progress","status":"in_progress","output":[]}).to_string(), "response.in_progress", None),
    ];
    for (index, (body, expected_type, error_code)) in cases.iter().enumerate() {
        *f.upstream.response_override.lock().unwrap() = Some(body.clone());
        let lane = format!("case-{index}");
        let model = format!("json-case-{index}");
        let background = !body.contains("foreground_");
        socket.send(tokio_tungstenite::tungstenite::Message::Text(
            json!({"type":"response.create","stream_id":lane,"model":model,"input":"fixture","background":background}).to_string().into()
        )).await.unwrap();
        let event = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while let Some(Ok(message)) = socket.next().await {
                if let Ok(text) = message.to_text() {
                    return serde_json::from_str::<Value>(text).unwrap();
                }
            }
            panic!("socket ended");
        })
        .await
        .unwrap();
        assert_eq!(event["stream_id"], lane, "{event}");
        assert_eq!(event["type"], *expected_type, "{body}: {event}");
        if expected_type.starts_with("response.") {
            assert_eq!(
                event["response"],
                serde_json::from_str::<Value>(body).unwrap()
            );
        } else if *error_code == Some("UPSTREAM_REQUEST_FAILED") {
            assert_eq!(event["error"]["code"], "vendor_error");
            assert_eq!(event["status"], 502);
        } else {
            assert_eq!(event["error"]["code"].as_str(), *error_code);
        }
        let stats = f.state.operations.statistics(Default::default()).unwrap();
        let row = stats["records"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["model"] == model)
            .unwrap();
        assert_eq!(
            row["status"],
            if *error_code == Some("REQUEST_CANCELLED") {
                "cancelled"
            } else if error_code.is_some() {
                "failed"
            } else {
                "succeeded"
            },
            "{row}"
        );
        assert_eq!(row["errorCode"].as_str(), *error_code, "{row}");
    }
    assert_eq!(
        f.upstream
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _, _)| path.ends_with("/responses"))
            .count(),
        cases.len()
    );
    assert_eq!(f.state.operations.snapshot()["active"], 0);
    socket.close(None).await.unwrap();
    server.abort();
}

#[tokio::test]
async fn mixed_group_native_prewarm_has_no_cancelled_inference() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let f = Fixture::new("http-sse").await;
    let native = f.state.profiles.create("native fixture").await.unwrap();
    f.state
        .operations
        .register_accounts(&[(native.id, native.name)])
        .unwrap();
    let provider=serde_json::from_value(json!({"id":"native","model":"test-model","baseUrl":f.base,"auth":"native-api-key","forwardHeaders":[],"requiredHeaders":[],"mcpServers":[]})).unwrap();
    f.state
        .operations
        .set_inference_route(native.id, f.revision(), Some(provider))
        .unwrap();
    let (status, value) = f
        .admin(
            &format!("/api/accounts/{}/activation", f.account),
            json!({"revision":f.revision(),"enabled":false}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{value}");
    let occupied = f
        .state
        .operations
        .begin(
            Some(native.id),
            None,
            "diagnostic",
            "test reservation",
            true,
        )
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/v1/responses", listener.local_addr().unwrap());
    let app = f.app.clone();
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let mut request = url.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("host", "127.0.0.1:4317".parse().unwrap());
    request.headers_mut().insert(
        "authorization",
        format!("Bearer {}", f.key).parse().unwrap(),
    );
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    socket.send(tokio_tungstenite::tungstenite::Message::Text(json!({"type":"response.create","model":"test-model","generate":false,"input":"prewarm only","reasoning":{"effort":"high"}}).to_string().into())).await.unwrap();
    let response = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while let Some(Ok(message)) = socket.next().await {
            let event: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
            if event["type"] == "response.completed" || event["type"] == "error" {
                return event;
            }
        }
        panic!("closed before completion")
    })
    .await
    .unwrap();
    socket.close(None).await.unwrap();
    task.abort();
    assert_eq!(response["type"], "response.completed", "{response}");
    let data = f.state.operations.statistics(Default::default()).unwrap();
    let rows: Vec<_> = data["records"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["kind"] == "inference")
        .collect();
    assert!(
        rows.is_empty(),
        "successful prewarm produced inference rows: {rows:?}"
    );
    assert_eq!(f.state.operations.snapshot()["active"], 1);
    assert_eq!(f.state.operations.snapshot()["queued"], 0);
    drop(occupied);
    assert_eq!(f.state.operations.snapshot()["active"], 0);
}

#[tokio::test]
async fn direct_prewarm_requires_websocket_and_preserves_generate_false() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    for transport in ["http-sse", "ws-first"] {
        let f = Fixture::new(transport).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/v1/responses", listener.local_addr().unwrap());
        let app = f.app.clone();
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut request = url.into_client_request().unwrap();
        request
            .headers_mut()
            .insert("host", "127.0.0.1:4317".parse().unwrap());
        request.headers_mut().insert(
            "authorization",
            format!("Bearer {}", f.key).parse().unwrap(),
        );
        let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
        socket.send(tokio_tungstenite::tungstenite::Message::Text(json!({"type":"response.create","model":"test-model","generate":false,"input":"prewarm only"}).to_string().into())).await.unwrap();
        let response = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while let Some(Ok(message)) = socket.next().await {
                let event: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
                if event["type"] == "response.completed" || event["type"] == "error" {
                    return event;
                }
            }
            panic!("closed before completion")
        })
        .await
        .unwrap();
        socket.close(None).await.unwrap();
        task.abort();
        let calls = f.upstream.calls.lock().unwrap();
        let generated: Vec<_> = calls
            .iter()
            .filter(|call| call.0.ends_with("responses") || call.0 == "ws")
            .collect();
        if transport == "http-sse" {
            assert_eq!(response["type"], "error", "{response}");
            assert!(generated.is_empty());
        } else {
            assert_eq!(response["type"], "response.completed", "{response}");
            assert_eq!(generated.len(), 1, "{calls:?}");
            let frame: Value = serde_json::from_slice(&generated[0].2).unwrap();
            assert_eq!(frame["generate"], false);
        }
    }
}

#[tokio::test]
async fn model_first_response_excludes_websocket_handshake_and_fallback_preparation() {
    for status in [0, 404] {
        let f = Fixture::new("ws-first").await;
        let gate = Arc::new(HandshakeGate::default());
        *f.upstream.ws_handshake.lock().unwrap() = Some(gate.clone());
        f.upstream.ws_status.store(status, Ordering::SeqCst);
        let pending = f.request(
            "POST",
            "/v1/responses",
            json!({"model":"test-model","input":"latency-fixture","stream":true}).to_string(),
            "application/json",
        );
        tokio::pin!(pending);
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            tokio::select! {
                _ = gate.entered.notified() => {},
                _ = &mut pending => panic!("request must wait for handshake"),
            }
        })
        .await
        .unwrap();
        // Poll the pending request while deliberately holding its handshake.
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {},
            _ = &mut pending => panic!("handshake must still be blocked"),
        }
        gate.resume.notify_one();
        let response = pending.await;
        if response.status() != StatusCode::OK {
            panic!(
                "handshake={status}, body={:?}",
                to_bytes(response.into_body(), 1024 * 1024).await.unwrap()
            );
        }
        let id = response.headers()["x-request-id"]
            .to_str()
            .unwrap()
            .to_owned();
        to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let data = f.state.operations.statistics(Default::default()).unwrap();
        let record = data["records"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == id)
            .unwrap();
        let model = record["firstDeltaMs"].as_u64().unwrap();
        let full = record["firstResponseMs"].as_u64().unwrap();
        assert!(model >= 25, "model wait remains counted: {record}");
        assert!(
            full >= model + 90,
            "handshake must be excluded only from model latency: {record}"
        );
        assert_eq!(record["waitMs"], 0);
    }
}

#[tokio::test]
async fn multiline_upstream_json_preserves_terminals_and_usage() {
    let f = Fixture::new("ws-first").await;
    for input in ["pretty-lf", "pretty-crlf", "binary-json"] {
        for stream in [false, true] {
            let response = f
                .request(
                    "POST",
                    "/v1/responses",
                    json!({"model":"test-model","input":input,"stream":stream}).to_string(),
                    "application/json",
                )
                .await;
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = to_bytes(response.into_body(), 16384).await.unwrap();
            let value: Value = if stream {
                let text = std::str::from_utf8(&bytes).unwrap();
                let terminal = text.trim_end().rsplit("\n\n").next().unwrap();
                let data = terminal
                    .lines()
                    .map(|s| s.strip_prefix("data: ").unwrap())
                    .collect::<Vec<_>>()
                    .join("\n");
                let event: Value = serde_json::from_str(&data).unwrap();
                assert_eq!(event["type"], "response.completed");
                event["response"].clone()
            } else {
                serde_json::from_slice(&bytes).unwrap()
            };
            assert_eq!(value["status"], "completed");
            assert_eq!(value["usage"]["total_tokens"], 2);
        }
    }
    assert_eq!(
        f.upstream
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _, _)| p == "ws")
            .count(),
        6
    );
}

#[tokio::test]
async fn both_delete_paths_close_the_cached_upstream_websocket() {
    for batch in [false, true] {
        let f = Fixture::new("ws-first").await;
        let (s, v) = f
            .json(
                "/v1/responses",
                json!({"model":"test-model","input":"hello"}),
            )
            .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(f.upstream.sockets.load(Ordering::SeqCst), 1);
        assert_eq!(f.upstream.closed_sockets.load(Ordering::SeqCst), 0);
        if batch {
            let (s, value) = f
                .admin(
                    "/api/accounts/batch",
                    json!({"action":"delete","revision":f.revision(),"accountIds":[f.account]}),
                )
                .await;
            assert_eq!(s, StatusCode::OK, "{value}");
            assert_eq!(value["status"], "completed", "{value}");
        } else {
            let response = f
                .app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("DELETE")
                        .uri(format!("/api/accounts/{}", f.account))
                        .header("host", "127.0.0.1:4317")
                        .header("origin", "http://127.0.0.1:4317")
                        .header("content-type", "application/json")
                        .body(Body::from(json!({"revision":f.revision()}).to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while f.upstream.closed_sockets.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("deleting an idle account should close its WebSocket");
    }
}

#[tokio::test]
async fn revoking_or_deleting_a_key_retires_only_its_cached_sockets() {
    for revoke in [true, false] {
        let mut f = Fixture::new("ws-first").await;
        let ops = f.state.operations.clone();
        let owner = ops.authenticate_api_key(&f.key).unwrap().key_id;
        let other = ops
            .create_api_key(
                serde_json::from_value(json!({"name":"other","groupIds":[DEFAULT_GROUP]})).unwrap(),
            )
            .unwrap();
        let request = json!({"model":"test-model","input":"hello"});
        for _ in 0..2 {
            let (status, body) = f.json("/v1/responses", request.clone()).await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        f.key = other.secret;
        let (s, v) = f.json("/v1/responses", request).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(f.upstream.sockets.load(Ordering::SeqCst), 3);
        let path = format!("/api/api-keys/{owner}");
        let (s, _) = f
            .admin(&path, json!({"revision":2,"state":"revoked"}))
            .await;
        assert_eq!(s, StatusCode::CONFLICT);
        if revoke {
            let (s, b) = f
                .admin(&path, json!({"revision":1,"state":"revoked"}))
                .await;
            assert_eq!(s, StatusCode::OK, "{b}");
        } else {
            let r = f
                .app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("DELETE")
                        .uri(&path)
                        .header("host", "127.0.0.1:4317")
                        .header("origin", "http://127.0.0.1:4317")
                        .header("content-type", "application/json")
                        .body(Body::from(json!({"revision":1}).to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK);
        }
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while f.upstream.closed_sockets.load(Ordering::SeqCst) < 2 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("retired key retained idle upstream sockets");
        let (s, b) = f
            .json(
                "/v1/responses",
                json!({"model":"test-model","input":"next","previous_response_id":v["id"]}),
            )
            .await;
        assert_eq!(s, StatusCode::OK, "{b}");
        assert_eq!(f.upstream.sockets.load(Ordering::SeqCst), 3);
        assert_eq!(f.upstream.closed_sockets.load(Ordering::SeqCst), 2);
        assert_eq!(ops.snapshot()["active"], 0);
    }
}

#[tokio::test]
async fn error_sse_without_a_terminal_finishes_the_websocket_lane_once() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};
    let f = Fixture::new("http-sse").await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/v1/responses", listener.local_addr().unwrap());
    let app = f.app.clone();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut request = url.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("host", "127.0.0.1:4317".parse().unwrap());
    request.headers_mut().insert(
        "authorization",
        format!("Bearer {}", f.key).parse().unwrap(),
    );
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    for (model, body, code, status) in [
        ("sse-503", ": unavailable\n\n", "UPSTREAM_UNAVAILABLE", 503),
        (
            "sse-done",
            "data: [DONE]\n\n",
            "UPSTREAM_INVALID_RESPONSE",
            502,
        ),
        (
            "sse-200",
            ": unavailable\n\n",
            "UPSTREAM_INVALID_RESPONSE",
            502,
        ),
        (
            "sse-503",
            "event: error\ndata: {\"error\":{\"code\":\"vendor_failure\"}}\n\n",
            "vendor_failure",
            503,
        ),
        (
            "sse-200",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"id\":\"ok\"}}\n\n",
            "",
            200,
        ),
    ] {
        f.upstream
            .sse_keep_open
            .store(model == "sse-done", Ordering::SeqCst);
        *f.upstream.event_override.lock().unwrap() = Some(body.into());
        socket
            .send(Message::Text(
                json!({"type":"response.create","stream_id":"main","model":model,"input":"x"})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        let msg = tokio::time::timeout(std::time::Duration::from_secs(3), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let event: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
        assert_eq!(event["stream_id"], "main");
        if status == 200 {
            assert_eq!(event["type"], "response.completed", "{event}");
        } else {
            assert_eq!(event["type"], "error");
            assert_eq!(event["error"]["code"], code);
            assert_eq!(event["status"], status);
        }
    }
    let stats = f.state.operations.statistics(Default::default()).unwrap();
    assert_eq!(stats["summary"]["inferenceFailed"], 4);
    assert_eq!(stats["summary"]["inferenceSucceeded"], 1);
    assert_eq!(f.state.operations.snapshot()["active"], 0);
    assert_eq!(
        f.upstream
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _, _)| p.ends_with("/responses"))
            .count(),
        5
    );
    socket.close(None).await.unwrap();
    server.abort();
}

#[tokio::test]
async fn expired_cursor_drops_only_its_connection_and_never_replays_or_cools_the_account() {
    for (code, recorded) in [
        ("websocket_connection_limit_reached", "UPSTREAM_WS_EXPIRED"),
        (
            "previous_response_not_found",
            "UPSTREAM_PREVIOUS_RESPONSE_NOT_FOUND",
        ),
    ] {
        let f = Fixture::new("ws-first").await;
        let send = |input: &str, prev: &Value| {
            let mut body = json!({"model":"test-model", "input":input});
            if !prev.is_null() {
                body["previous_response_id"] = prev.clone();
            }
            f.json("/v1/responses", body)
        };
        let (status, first) = send("first", &Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        let (_, other) = send("sibling", &Value::Null).await;
        let (status, failed) = send(code, &first["id"]).await;
        // An API-key route keeps the provider's own wire status and JSON.
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(failed["error"]["code"], code);
        let ops = &f.state.operations;
        assert_eq!(
            ops.snapshot()["accounts"][0]["health"]["state"],
            "available"
        );
        let stats = ops.statistics(Default::default()).unwrap();
        assert!(
            stats["records"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["errorCode"] == recorded)
        );
        let (status, stale) = send("stale", &first["id"]).await;
        assert_eq!(status, StatusCode::CONFLICT, "{stale}");
        assert_eq!(stale["error"]["code"], "RESPONSE_CHAIN_MISMATCH");
        assert_eq!(send("sibling next", &other["id"]).await.0, StatusCode::OK);
        assert_eq!(f.upstream.sockets.load(Ordering::SeqCst), 2);
        assert_eq!(send("full history", &Value::Null).await.0, StatusCode::OK);
        assert_eq!(f.upstream.sockets.load(Ordering::SeqCst), 3);
        assert_eq!(
            f.upstream
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|v| v.0 == "ws")
                .count(),
            5
        );
        assert_eq!(ops.snapshot()["active"], 0);
    }
}

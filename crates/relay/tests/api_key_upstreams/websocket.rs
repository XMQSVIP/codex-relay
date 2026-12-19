use super::*;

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
        socket.send(tokio_tungstenite::tungstenite::Message::Text(json!({"type":"response.create","stream_id":"main","model":"ws-alias","input":"hello","vendor":true,"context_management":policy}).to_string().into())).await.unwrap();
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
        (json!({"id":"json_cancelled","status":"cancelled","output":[]}).to_string(), "error", Some("REQUEST_CANCELLED")),
        (json!({"id":"json_completed","status":"completed","output":[]}).to_string(), "response.completed", None),
        (json!({"id":"json_queued","status":"queued","output":[]}).to_string(), "response.queued", None),
        (json!({"id":"json_progress","status":"in_progress","output":[]}).to_string(), "response.in_progress", None),
    ];
    for (index, (body, expected_type, error_code)) in cases.iter().enumerate() {
        *f.upstream.response_override.lock().unwrap() = Some(body.clone());
        let lane = format!("case-{index}");
        let model = format!("json-case-{index}");
        socket.send(tokio_tungstenite::tungstenite::Message::Text(
            json!({"type":"response.create","stream_id":lane,"model":model,"input":"fixture","background":true}).to_string().into()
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

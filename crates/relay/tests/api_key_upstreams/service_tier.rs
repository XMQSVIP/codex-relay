use super::*;

#[tokio::test]
async fn actual_service_tier_is_reported_independently_of_forced_fast_mode() {
    for transport in ["http-sse", "ws-first"] {
        let f = Fixture::new(transport).await;
        let id = f
            .state
            .operations
            .authenticate_api_key(&f.key)
            .unwrap()
            .key_id;
        let (status, body) = f
            .admin(
                &format!("/api/api-keys/{id}"),
                json!({"revision":1,"fastMode":true}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        for (reported, expected) in [
            (json!("priority"), json!("priority")),
            (json!("default"), json!("default")),
            (json!("flex"), json!("flex")),
            (json!("fast"), json!("fast")),
            (Value::Null, Value::Null),
            (json!(true), Value::Null),
            (json!(""), Value::Null),
            (json!("x".repeat(65)), Value::Null),
        ] {
            *f.upstream.response_tier.lock().unwrap() = reported.clone();
            for (path, streaming) in [
                ("/v1/responses", false),
                ("/v1/responses", true),
                ("/v1/responses/compact", false),
            ] {
                let response = f.request("POST", path,
                    json!({"model":"test-model","input":"hello","service_tier":"default","stream":streaming}).to_string(),
                    "application/json",
                ).await;
                assert_eq!(response.status(), StatusCode::OK);
                let request_id = response.headers()["x-request-id"]
                    .to_str()
                    .unwrap()
                    .to_owned();
                let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
                let returned: Value = if streaming {
                    String::from_utf8(bytes.to_vec())
                        .unwrap()
                        .lines()
                        .filter_map(|line| line.strip_prefix("data: "))
                        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                        .find(|event| event["type"] == "response.completed")
                        .unwrap()["response"]
                        .clone()
                } else {
                    serde_json::from_slice(&bytes).unwrap()
                };
                assert_eq!(returned["service_tier"], reported);
                let records = f.state.operations.statistics(Default::default()).unwrap();
                let row = records["records"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|row| row["id"] == request_id)
                    .unwrap();
                assert_eq!(row["serviceTier"], "fast");
                assert_eq!(
                    row["responseServiceTier"], expected,
                    "{transport} {path} streaming={streaming}"
                );
            }
        }
    }
}

#[tokio::test]
async fn fast_key_overrides_tiers_on_http_and_websocket_upstreams() {
    for transport in ["http-sse", "ws-first"] {
        let f = Fixture::new(transport).await;
        let id = f
            .state
            .operations
            .authenticate_api_key(&f.key)
            .unwrap()
            .key_id;
        for (index, enabled) in [true, false].into_iter().enumerate() {
            let (status, body) = f
                .admin(
                    &format!("/api/api-keys/{id}"),
                    json!({"revision":index + 1,"fastMode":enabled}),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            for path in ["/v1/responses", "/v1/responses/compact"] {
                for tier in [
                    None,
                    Some("auto"),
                    Some("default"),
                    Some("flex"),
                    Some("priority"),
                    Some("fast"),
                ] {
                    let mut request = json!({"model":"test-model","input":"hello","metadata":{"service_tier":"nested"}});
                    if let Some(tier) = tier {
                        request["service_tier"] = json!(tier);
                    }
                    let (status, body) = f.json(path, request).await;
                    assert_eq!(status, StatusCode::OK, "{body}");
                    let captured: Value =
                        serde_json::from_slice(&f.upstream.calls.lock().unwrap().last().unwrap().2)
                            .unwrap();
                    assert_eq!(
                        captured["service_tier"],
                        if enabled { json!("fast") } else { json!(tier) }
                    );
                    assert_eq!(captured["metadata"]["service_tier"], "nested");
                    let records = f.state.operations.statistics(Default::default()).unwrap();
                    assert_eq!(
                        records["records"][0]["serviceTier"],
                        captured["service_tier"]
                    );
                }
            }
        }
    }
}
#[tokio::test]
async fn downstream_websocket_uses_latest_fast_key_setting_per_turn() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let f = Fixture::new("ws-first").await;
    let id = f
        .state
        .operations
        .authenticate_api_key(&f.key)
        .unwrap()
        .key_id;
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
    for (index, enabled) in [true, false].into_iter().enumerate() {
        let actual_tier = if enabled { "default" } else { "priority" };
        *f.upstream.response_tier.lock().unwrap() = json!(actual_tier);
        let (status, body) = f
            .admin(
                &format!("/api/api-keys/{id}"),
                json!({"revision":index+1,"fastMode":enabled}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        socket.send(tokio_tungstenite::tungstenite::Message::Text(json!({"type":"response.create","model":"test-model","input":"hello","service_tier":"default"}).to_string().into())).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(Ok(message)) = socket.next().await {
                if let Ok(text) = message.to_text() {
                    let event: Value = serde_json::from_str(text).unwrap();
                    assert_ne!(event["type"], "error", "{event}");
                    if event["type"] == "response.completed" {
                        assert_eq!(event["response"]["service_tier"], actual_tier);
                        return;
                    }
                }
            }
            panic!("socket ended");
        })
        .await
        .unwrap();
        let captured: Value =
            serde_json::from_slice(&f.upstream.calls.lock().unwrap().last().unwrap().2).unwrap();
        assert_eq!(
            captured["service_tier"],
            if enabled { "fast" } else { "default" }
        );
        let records = f.state.operations.statistics(Default::default()).unwrap();
        assert_eq!(
            records["records"][0]["serviceTier"],
            captured["service_tier"]
        );
        assert_eq!(records["records"][0]["responseServiceTier"], actual_tier);
    }
    socket.close(None).await.unwrap();
    task.abort();
}

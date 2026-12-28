use super::*;

#[tokio::test]
async fn standalone_search_preserves_protocol_credentials_and_records_every_outcome() {
    // ws-first 也必须对独立 Search 使用 HTTP，不能把 commands 改造成 Responses。
    let f = Fixture::new("ws-first").await;
    for path in ["/v1/alpha/search", "/v1/unknown-search-path"] {
        let response = f
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(path)
                    .header("host", "127.0.0.1:4317")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(response.headers().contains_key("x-request-id"));
    }
    let body = json!({"id":"search-session","model":"test-model","commands":{"search_query":[{"q":"PRIVATE_QUERY"}]},
        "input":[{"role":"user","content":"PRIVATE_CONTEXT"}],"settings":{"external_web_access":true},"reasoning":{"effort":"high"},"future_field":42});
    let response = f
        .request(
            "POST",
            "/v1/alpha/search",
            body.to_string(),
            "application/json; charset=utf-8",
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let id = response.headers()["x-request-id"]
        .to_str()
        .unwrap()
        .to_owned();
    let output: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await.unwrap())
            .unwrap();
    assert_eq!(output["encrypted_output"], "OPAQUE_SEARCH");
    assert_eq!(output["results"][0]["ref_id"], "turn0search0");
    assert_eq!(output["unknown"]["kept"], true);
    {
        let calls = f.upstream.calls.lock().unwrap();
        let (path, auth, bytes) = calls.last().unwrap();
        assert_eq!(path, "/prefix/v1/alpha/search");
        assert_eq!(auth, "Bearer upstream-test-secret");
        assert_eq!(serde_json::from_slice::<Value>(bytes).unwrap(), body);
    }
    let records = f.state.operations.statistics(Default::default()).unwrap();
    let row = records["records"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == id)
        .unwrap();
    assert_eq!(row["action"], "web.search");
    assert_eq!(row["upstreamTransport"], "http");
    assert_eq!(row["directReason"], "API Key 账户使用上游直连");
    assert_eq!(row["status"], "succeeded");
    assert!(row["inputTokens"].is_null() && row["outputTokens"].is_null());
    assert!(!records.to_string().contains("PRIVATE_QUERY"));
    let continued = json!({"id":"search-session","model":"test-model","commands":{"open":[{"ref_id":"turn0search0"}]},"input":[{"encrypted_content":"OPAQUE_SEARCH"}]});
    assert_eq!(
        f.request(
            "POST",
            "/v1/alpha/search",
            continued.to_string(),
            "application/json"
        )
        .await
        .status(),
        StatusCode::OK
    );
    let changed = json!({"id":"search-session","model":"another-model","commands":{}});
    assert_eq!(
        f.request(
            "POST",
            "/v1/alpha/search",
            changed.to_string(),
            "application/json"
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    for (path, method, input, status, code) in [
        (
            "/v1/alpha/search",
            "POST",
            json!({"input":"PRIVATE_QUERY"}),
            400,
            "INVALID_INPUT",
        ),
        (
            "/v1/alpha/search",
            "GET",
            json!({}),
            405,
            "METHOD_NOT_ALLOWED",
        ),
        (
            "/v1/unsupported",
            "POST",
            json!({"secret":"PRIVATE_QUERY"}),
            404,
            "ENDPOINT_NOT_SUPPORTED",
        ),
        (
            "/v1/alpha/search",
            "POST",
            json!({"id":"error","model":"error-429","commands":{}}),
            429,
            "upstream_exact",
        ),
        (
            "/v1/alpha/search",
            "POST",
            json!({"id":"bad-response","model":"test-model","commands":{"test_mode":"malformed"}}),
            502,
            "UPSTREAM_INVALID_RESPONSE",
        ),
    ] {
        // The limit must not suspend the independent session checks below.
        let limited;
        let f = if status == 429 {
            limited = Fixture::new("ws-first").await;
            &limited
        } else {
            &f
        };
        let response = f
            .request(method, path, input.to_string(), "application/json")
            .await;
        assert_eq!(response.status().as_u16(), status);
        let id = response.headers()["x-request-id"]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["error"]["code"], code);
        let saved = f.state.operations.request_content(id).unwrap();
        assert_eq!(saved["response"]["statusCode"], status);
        assert!(!saved.to_string().contains("PRIVATE_QUERY"));
    }
    assert_eq!(f.upstream.sockets.load(Ordering::SeqCst), 0);
    // 同一个搜索 ID 在其他 Key 下是独立会话，不继承原 Key 的模型或引用绑定。
    let other_key = f
        .state
        .operations
        .create_api_key(
            serde_json::from_value::<ApiKeyCreate>(
                json!({"name":"other search caller","groupIds":[DEFAULT_GROUP]}),
            )
            .unwrap(),
        )
        .unwrap()
        .secret;
    let response = f
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/alpha/search")
                .header("host", "127.0.0.1:4317")
                .header("authorization", format!("Bearer {other_key}"))
                .header("content-type", "application/json")
                .body(Body::from(changed.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn standalone_search_records_confirmed_usage_even_on_failure() {
    let f = Fixture::new("ws-first").await;
    for (mode, status) in [("usage", 200), ("usage-error", 400), ("usage-invalid", 502)] {
        let body = json!({"id":mode,"model":"test-model","commands":{"test_mode":mode}});
        let response = f
            .request(
                "POST",
                "/v1/alpha/search",
                body.to_string(),
                "application/json",
            )
            .await;
        assert_eq!(response.status().as_u16(), status);
        let id = response.headers()["x-request-id"].to_str().unwrap();
        let records = f.state.operations.statistics(Default::default()).unwrap();
        let row = records["records"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == id)
            .unwrap();
        assert_eq!(
            row["status"],
            if status == 200 { "succeeded" } else { "failed" }
        );
        assert_eq!(row["inputTokens"], 12);
        assert_eq!(row["outputTokens"], 4);
        assert_eq!(row["cachedInputTokens"], 3);
    }
}

#[tokio::test]
async fn standalone_search_disconnect_cancels_without_replay_and_releases_capacity() {
    let f = Fixture::new("http-sse").await;
    let app = f.app.clone();
    let request = Request::builder()
        .method("POST")
        .uri("/v1/alpha/search")
        .header("host", "127.0.0.1:4317")
        .header("authorization", format!("Bearer {}", f.key))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"id":"cancel-search","model":"test-model","commands":{"test_mode":"slow"}})
                .to_string(),
        ))
        .unwrap();
    let running = tokio::spawn(async move { app.oneshot(request).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !f
            .upstream
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.0.ends_with("/alpha/search"))
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    running.abort();
    let _ = running.await;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let rows = f.state.operations.statistics(Default::default()).unwrap();
            if rows["records"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["action"] == "web.search" && r["status"] == "cancelled")
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        f.upstream
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.0.ends_with("/alpha/search"))
            .count(),
        1
    );
    assert_eq!(
        f.request(
            "POST",
            "/v1/alpha/search",
            json!({"id":"after-cancel","model":"test-model","commands":{}}).to_string(),
            "application/json"
        )
        .await
        .status(),
        StatusCode::OK
    );
}

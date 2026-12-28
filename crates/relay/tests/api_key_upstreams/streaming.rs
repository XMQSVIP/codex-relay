use super::*;

#[tokio::test]
async fn disconnect_after_sse_terminal_preserves_model_result_and_usage() {
    use futures_util::StreamExt;
    for (status, outcome, error) in [
        ("completed", "completed", None),
        ("failed", "failed", Some("UPSTREAM_REQUEST_FAILED")),
        ("incomplete", "failed", Some("UPSTREAM_INCOMPLETE")),
        ("in_progress", "cancelled", None),
    ] {
        let f = Fixture::new("http-sse").await;
        f.upstream.sse_keep_open.store(true, Ordering::SeqCst);
        *f.upstream.sse_status.lock().unwrap() = Some(status.into());
        let response = f
            .request(
                "POST",
                "/v1/responses",
                json!({"model":"test-model","input":"x","stream":true}).to_string(),
                "application/json",
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body().into_data_stream();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            let mut wire = Vec::new();
            loop {
                wire.extend_from_slice(&body.next().await.unwrap().unwrap());
                if wire.ends_with(b"\n\n")
                    && String::from_utf8_lossy(&wire).contains(&format!("response.{status}"))
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
        drop(body);
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let records = f.state.operations.statistics(Default::default()).unwrap();
                let record = &records["records"][0];
                if record["deliveryStatus"] == "disconnected" {
                    assert_eq!(
                        record["modelOutcome"], outcome,
                        "terminal={status}: {record}"
                    );
                    if let Some(error) = error {
                        assert_eq!(record["errorCode"], error);
                    }
                    if status == "in_progress" {
                        assert!(record["inputTokens"].is_null());
                        assert!(record["outputTokens"].is_null());
                    } else {
                        assert_eq!(record["inputTokens"], 4);
                        assert_eq!(record["outputTokens"], 2);
                    }
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(f.state.operations.snapshot()["active"], 0);
        assert_eq!(
            f.upstream
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(path, _, _)| path.ends_with("/responses"))
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn streaming_first_response_uses_a_timestamp_instead_of_an_elapsed_duration() {
    let f = Fixture::new("http-sse").await;
    let response = f
        .request(
            "POST",
            "/v1/responses",
            json!({
                "model":"test-model","input":"latency-fixture","stream":true
            })
            .to_string(),
            "application/json",
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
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
    let first = record["firstDeltaMs"].as_u64().unwrap();
    assert!(
        first >= 25,
        "upstream delay must not collapse to zero: {record}"
    );
    assert!(first <= record["totalMs"].as_u64().unwrap());
}

#[tokio::test]
async fn event_stream_content_type_variants_preserve_usage_and_response_ownership() {
    let f = Fixture::new("http-sse").await;
    assert_eq!(
        f.admin("/api/settings/debug", json!({"enabled":true,"revision":0}))
            .await
            .0,
        StatusCode::OK
    );
    for content_type in [
        "Text/Event-Stream",
        "TEXT/EVENT-STREAM; charset=utf-8",
        "text/event-stream ; charset=utf-8",
    ] {
        *f.upstream.response_content_type.lock().unwrap() = Some(content_type.into());
        let response = f
            .request(
                "POST",
                "/v1/responses",
                json!({"model":"test-model","input":"plain-history-fixture","stream":true})
                    .to_string(),
                "application/json",
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let request_id = response.headers()["x-request-id"]
            .to_str()
            .unwrap()
            .to_owned();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let completed = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|data| serde_json::from_str::<Value>(data).ok())
            .find(|event| event["type"] == "response.completed")
            .unwrap();
        let data = f.state.operations.statistics(Default::default()).unwrap();
        let row = data["records"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == request_id)
            .unwrap();
        assert_eq!(row["upstreamTransport"], "sse", "{content_type}");
        let debug = f
            .state
            .operations
            .request_content(request_id.parse().unwrap())
            .unwrap();
        assert_eq!(debug["response"]["transport"], "sse", "{content_type}");
        assert_eq!(row["inputTokens"], 4, "{content_type}: {row}");
        assert_eq!(row["outputTokens"], 2, "{content_type}: {row}");
        assert!(row["firstDeltaMs"].is_u64(), "{content_type}: {row}");
        let retrieved = f
            .request(
                "GET",
                &format!(
                    "/v1/responses/{}",
                    completed["response"]["id"].as_str().unwrap()
                ),
                Body::empty(),
                "application/json",
            )
            .await;
        assert_eq!(
            retrieved.status(),
            StatusCode::OK,
            "{content_type}: response binding was lost"
        );
        to_bytes(retrieved.into_body(), 1024 * 1024).await.unwrap();
    }
}

#[tokio::test]
async fn event_stream_layouts_preserve_wire_bytes_usage_and_ownership() {
    let f = Fixture::new("http-sse").await;
    for (line, blank) in [("\n", "\n"), ("\r", "\r"), ("\n", "\r\n"), ("\r\n", "\r")] {
        *f.upstream.sse_layout.lock().unwrap() = Some((line.into(), blank.into()));
        let response = f
            .request(
                "POST",
                "/v1/responses",
                json!({"model":"test-model","input":"plain-history-fixture","stream":true})
                    .to_string(),
                "application/json",
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let request_id = response.headers()["x-request-id"]
            .to_str()
            .unwrap()
            .to_owned();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let wire = std::str::from_utf8(&bytes).unwrap();
        assert!(wire.starts_with('\u{feff}'));
        assert!(wire.contains(&format!(": comment{blank}{blank}")));
        let data = f.state.operations.statistics(Default::default()).unwrap();
        let row = data["records"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == request_id)
            .unwrap();
        assert_eq!(row["status"], "succeeded", "{row}");
        assert_eq!(row["inputTokens"], 4);
        assert_eq!(row["outputTokens"], 2);
        assert!(row["firstDeltaMs"].is_u64());
        let completed: Value = wire
            .split(['\r', '\n'])
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|data| serde_json::from_str::<Value>(data).ok())
            .find(|event| event["type"] == "response.completed")
            .unwrap();
        let retrieved = f
            .request(
                "GET",
                &format!(
                    "/v1/responses/{}",
                    completed["response"]["id"].as_str().unwrap()
                ),
                Body::empty(),
                "application/json",
            )
            .await;
        assert_eq!(retrieved.status(), StatusCode::OK);
        to_bytes(retrieved.into_body(), 1024 * 1024).await.unwrap();
    }
}

#[tokio::test]
async fn wrapped_websocket_error_keeps_status_and_only_uses_the_nested_retry_hint() {
    let f = Fixture::new("ws-first").await;
    let response = f
        .request(
            "POST",
            "/v1/responses",
            json!({"model":"test-model","input":"wrapped-error"}).to_string(),
            "application/json",
        )
        .await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()["retry-after"], "11");
    assert!(!response.headers().contains_key("x-private"));
    let _ = to_bytes(response.into_body(), 4096).await.unwrap();
    let ops = &f.state.operations;
    let health = &ops.snapshot()["accounts"][0]["health"];
    assert_eq!(health["state"], "cooling");
    assert_eq!(
        ops.statistics(Default::default()).unwrap()["records"][0]["errorCode"],
        "UPSTREAM_RATE_LIMITED"
    );
    assert_eq!(ops.snapshot()["active"], 0);
    assert_eq!(
        f.upstream
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.0 == "ws")
            .count(),
        1
    );
}

#[tokio::test]
async fn stalled_stream_releases_the_lease_without_replay() {
    use futures_util::StreamExt;
    let f = Fixture::new("http-sse").await;
    f.upstream.sse_keep_open.store(true, Ordering::SeqCst);
    *f.upstream.sse_status.lock().unwrap() = Some("in_progress".into());
    let response = f
        .request(
            "POST",
            "/v1/responses",
            json!({"model":"test-model","input":"x","stream":true}).to_string(),
            "application/json",
        )
        .await;
    let mut body = response.into_body().into_data_stream();
    assert!(body.next().await.unwrap().is_ok());
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(301)).await;
    assert!(body.next().await.unwrap().is_err());
    assert!(body.next().await.is_none());
    let ops = &f.state.operations;
    assert_eq!(ops.snapshot()["active"], 0);
    let stats = ops.statistics(Default::default()).unwrap();
    assert_eq!(stats["records"][0]["errorCode"], "UPSTREAM_TIMEOUT");
    assert_eq!(
        f.upstream
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.0.ends_with("/responses"))
            .count(),
        1
    );
}

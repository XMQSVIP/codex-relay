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
async fn long_generation_renews_only_on_progress_over_http_ws_and_upgrade_fallback() {
    use futures_util::StreamExt;
    use std::time::Duration;
    for (mode, reject_upgrade, stall) in [
        ("http-sse", false, false),
        ("ws-first", false, false),
        ("ws-first", true, false),
        ("http-sse", false, true),
        ("ws-first", false, true),
    ] {
        let f = Fixture::new(mode).await;
        if reject_upgrade {
            f.upstream.ws_status.store(426, Ordering::SeqCst);
        }
        let (tx, rx) = tokio::sync::mpsc::channel(2);
        *f.upstream.events.lock().unwrap() = Some(rx);
        tx.send(
            json!({"type":"response.created","response":{"id":"resp_long","status":"in_progress"}}),
        )
        .await
        .unwrap();
        let response = f
            .request(
                "POST",
                "/v1/responses",
                json!({"model":"test-model","stream":true,"input":[
                    {"role":"user","content":"run tool"},
                    {"type":"function_call","name":"echo","call_id":"c","arguments":"{}"},
                    {"type":"function_call_output","call_id":"c","output":"ok"}
                ]})
                .to_string(),
                "application/json",
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body().into_data_stream();
        let start = tokio::time::Instant::now();
        let delta = json!({"type":"response.reasoning_summary_text.delta","delta":"thinking"});
        for (elapsed, next) in [
            (0, None),
            (100, Some(delta.clone())),
            (1000, Some(delta)),
            (
                1000,
                Some(json!({"type":"response.output_text.delta","delta":"OK"})),
            ),
        ] {
            // Advance only between acknowledged frames so loopback I/O cannot
            // trigger Tokio's automatic jump to the next idle deadline.
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(elapsed)).await;
            tokio::time::resume();
            let expected = next
                .as_ref()
                .map_or("response.created", |v| v["type"].as_str().unwrap());
            if let Some(event) = &next {
                tx.send(event.clone()).await.unwrap();
            }
            let frame = tokio::time::timeout(Duration::from_secs(3), body.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let frame = String::from_utf8_lossy(&frame);
            assert!(frame.contains(expected), "{mode}: {frame}");
        }
        assert!(start.elapsed() > Duration::from_secs(1800));
        assert_eq!(f.state.operations.snapshot()["active"], 1);
        if stall {
            // Keep the upstream open past the renewed text deadline.
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(301)).await;
            tokio::time::resume();
        } else {
            tx.send(json!({"type":"response.completed","response":{"id":"resp_long","status":"completed","output":[],"usage":{"input_tokens":4,"output_tokens":2,"total_tokens":6}}})).await.unwrap();
            drop(tx);
        }
        let mut tail = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(chunk) = body.next().await {
                tail.extend_from_slice(&chunk.unwrap());
            }
        })
        .await
        .unwrap();
        let tail = String::from_utf8_lossy(&tail);
        let stats = f.state.operations.statistics(Default::default()).unwrap();
        if stall {
            assert!(
                tail.contains("UPSTREAM_TIMEOUT") && tail.contains("300"),
                "{tail}"
            );
            assert_eq!(stats["records"][0]["errorCode"], "UPSTREAM_TIMEOUT");
        } else {
            assert!(tail.contains("response.completed"), "{tail}");
            assert_eq!(stats["summary"]["totalTokens"], 6);
        }
        assert_eq!(f.state.operations.snapshot()["active"], 0);
        assert_eq!(
            f.upstream
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c.0 == "ws" || c.0.ends_with("/responses"))
                .count(),
            1
        );
    }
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
    let failed = body.next().await.unwrap().unwrap();
    let wire = std::str::from_utf8(&failed).unwrap();
    assert!(wire.starts_with("event: response.failed\n"));
    assert!(wire.contains("UPSTREAM_TIMEOUT"));
    assert!(wire.contains("resp_"));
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

#[tokio::test]
async fn sse_terminal_releases_the_http_slot_even_when_the_provider_never_closes() {
    use futures_util::StreamExt;
    let f = Fixture::new("http-sse").await;
    f.upstream.sse_keep_open.store(true, Ordering::SeqCst);
    let r = f
        .request(
            "POST",
            "/v1/responses",
            json!({"model":"test-model","input":"x","stream":true}).to_string(),
            "application/json",
        )
        .await;
    let mut stream = r.into_body().into_data_stream();
    let first = stream.next().await.unwrap().unwrap();
    assert!(
        std::str::from_utf8(&first)
            .unwrap()
            .contains("response.completed")
    );
    tokio::time::pause();
    let start = tokio::time::Instant::now();
    assert!(stream.next().await.is_none());
    assert!(start.elapsed() <= std::time::Duration::from_secs(6));
    assert_eq!(f.state.operations.snapshot()["active"], 0);
    let stats = f.state.operations.statistics(Default::default()).unwrap();
    assert_eq!(stats["summary"]["totalTokens"], 6);
    assert_eq!(stats["records"][0]["status"], "succeeded");
}

#[tokio::test]
async fn tool_followup_preserves_complete_streams_and_never_seals_a_partial_frame() {
    for (tail, success) in [
        (
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_after_tool\",\"status\":\"completed\",\"output\":[]}}\n\ndata: [DONE]\n\n",
            true,
        ),
        ("data: {\"type\":\"response.output_item.done\"", false),
        ("", false),
    ] {
        let f = Fixture::new("http-sse").await;
        let input = json!([{"role":"user","content":"run tool"},
            {"type":"function_call","name":"echo","call_id":"c","arguments":"{}"},
            {"type":"function_call_output","call_id":"c","output":"ok"}]);
        let wire = format!(
            "data: {{\"type\":\"response.created\",\"sequence_number\":8,\"response\":{{\"id\":\"resp_after_tool\"}}}}\n\n{tail}"
        );
        *f.upstream.event_override.lock().unwrap() = Some(wire.clone());
        f.upstream.sse_keep_open.store(success, Ordering::SeqCst);
        let response = f
            .request(
                "POST",
                "/v1/responses",
                json!({"model":"test-model","input":input,"stream":true}).to_string(),
                "application/json",
            )
            .await;
        let body = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            to_bytes(response.into_body(), 8192),
        )
        .await
        .expect("do not wait for the provider after [DONE]");
        if success {
            assert_eq!(body.unwrap(), wire);
        } else if tail.is_empty() {
            let body = String::from_utf8(body.unwrap().to_vec()).unwrap();
            assert!(body.starts_with(&wire));
            assert_eq!(body.matches("event: response.failed").count(), 1);
            let last = body
                .lines()
                .filter_map(|s| s.strip_prefix("data: "))
                .next_back()
                .unwrap();
            let event: Value = serde_json::from_str(last).unwrap();
            assert_eq!(event["sequence_number"], 9);
            assert_eq!(event["response"]["id"], "resp_after_tool");
            assert_eq!(
                event["response"]["error"]["code"],
                "UPSTREAM_INVALID_RESPONSE"
            );
        } else {
            assert!(body.is_err());
        }
        assert_eq!(f.state.operations.snapshot()["active"], 0);
        let stats = f.state.operations.statistics(Default::default()).unwrap();
        assert_eq!(
            stats["records"][0]["status"],
            if success { "succeeded" } else { "failed" }
        );
        assert_eq!(
            f.upstream
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(p, _, _)| p.ends_with("/responses"))
                .count(),
            1
        );
    }
}

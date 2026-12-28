use super::*;

// Activation may also perform a GET on the model catalog.
fn submitted(f: &Fixture) -> usize {
    f.upstream
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(path, _, _)| !path.ends_with("/models"))
        .count()
}

fn response(id: &str) -> Value {
    json!({"id":id,"model":"test-model","object":"response","status":"completed",
        "output":[{"id":"msg","type":"message","role":"assistant","content":[{"type":"output_text","text":"ANSWER"}]}],
        "usage":{"input_tokens":4,"output_tokens":2,"total_tokens":6}})
}

fn inject(f: &Fixture, sql: &str) {
    let path = f
        ._root
        .path()
        .join("accounts/operations/operations.sqlite3");
    assert!(path.is_file());
    rusqlite::Connection::open(path)
        .unwrap()
        .execute_batch(sql)
        .unwrap();
}

#[tokio::test]
async fn storage_failure_does_not_lose_a_completed_generation_or_fabricate_ownership() {
    for (transport, stream) in [("ws-first", false), ("http-sse", true), ("http-sse", false)] {
        let f = Fixture::new(transport).await;
        inject(
            &f,
            "CREATE TRIGGER reject_id BEFORE INSERT ON response_affinities BEGIN SELECT RAISE(ABORT,'fixture'); END;",
        );
        let r = f
            .request(
                "POST",
                "/v1/responses",
                json!({"model":"test-model","input":"x","stream":stream}).to_string(),
                "application/json",
            )
            .await;
        assert_eq!(r.status(), StatusCode::OK);
        let bytes = to_bytes(r.into_body(), 8192).await.unwrap();
        let body = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(body.contains("completed"), "{body}");
        let ops = &f.state.operations;
        let stats = ops.statistics(Default::default()).unwrap();
        let row = &stats["records"][0];
        assert_eq!(row["status"], "succeeded");
        assert_eq!(row["modelOutcome"], "completed");
        assert_eq!(row["errorCode"], "RESPONSE_STORAGE");
        assert_eq!(row["failureStage"], "response_storage");
        assert_eq!(
            stats["summary"]["totalTokens"],
            if transport == "ws-first" { 2 } else { 6 }
        );
        let id = if transport == "ws-first" {
            "ws_0"
        } else {
            "resp_0"
        };
        assert!(body.contains(id));
        let (status, _) = f
            .json(
                "/v1/responses",
                json!({"model":"test-model","previous_response_id":id,"input":"continue"}),
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(submitted(&f), 1);
        assert_eq!(ops.snapshot()["active"], 0);
    }
}

#[tokio::test]
async fn colliding_and_unusable_response_ids_cannot_replace_the_first_owner() {
    let f = Fixture::new("http-sse").await;
    for (id, model, warning) in [
        ("resp_shared", "a", None),
        ("resp_shared", "b", Some("RESPONSE_CHAIN_MISMATCH")),
        ("resp_vendor+abc=", "b", Some("RESPONSE_ID_UNSUPPORTED")),
    ] {
        *f.upstream.response_override.lock().unwrap() = Some(response(id).to_string());
        let (status, result) = f
            .json("/v1/responses", json!({"model":model,"input":"x"}))
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(result, response(id));
        if let Some(code) = warning {
            let stats = f.state.operations.statistics(Default::default()).unwrap();
            assert!(
                stats["records"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r["errorCode"] == code && r["modelOutcome"] == "completed")
            );
        }
    }
    let (status, _) = f
        .json(
            "/v1/responses",
            json!({"model":"b","previous_response_id":"resp_shared","input":"next"}),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(submitted(&f), 3);
}

#[tokio::test]
async fn first_sse_terminal_wins_even_when_output_storage_or_trailers_fail() {
    for storage_error in [false, true] {
        let f = Fixture::new("http-sse").await;
        if storage_error {
            inject(
                &f,
                "CREATE TRIGGER reject_output BEFORE INSERT ON response_history WHEN substr(NEW.fingerprint,1,1)=x'01' BEGIN SELECT RAISE(ABORT,'fixture'); END;",
            );
        }
        let terminal = json!({"response":response("resp_saved")});
        let late = json!({"type":"error","error":{"code":"rate_limit_exceeded"}});
        let raw = format!("event: response.completed\ndata: {terminal}\n\ndata: {late}\n\n");
        *f.upstream.event_override.lock().unwrap() = Some(raw.clone());
        let r = f
            .request(
                "POST",
                "/v1/responses",
                json!({"model":"test-model","input":"x","stream":true}).to_string(),
                "application/json",
            )
            .await;
        assert_eq!(
            to_bytes(r.into_body(), 8192).await.unwrap().as_ref(),
            raw.as_bytes()
        );
        let ops = &f.state.operations;
        let stats = ops.statistics(Default::default()).unwrap();
        let row = &stats["records"][0];
        assert_eq!(row["modelOutcome"], "completed");
        assert_eq!(
            row["errorCode"],
            if storage_error {
                "RESPONSE_STORAGE"
            } else {
                "UPSTREAM_TRAILER_ERROR"
            }
        );
        assert_eq!(stats["summary"]["totalTokens"], 6);
        assert_eq!(
            ops.snapshot()["accounts"][0]["health"]["state"],
            "available"
        );
    }
}

#[tokio::test]
async fn settlement_failure_returns_the_result_and_releases_capacity() {
    for (path, body, field) in [
        (
            "/v1/responses",
            json!({"model":"test-model","input":"hello"}),
            "output",
        ),
        (
            "/v1/images/generations",
            json!({"model":"test-model","prompt":"x"}),
            "data",
        ),
        (
            "/v1/alpha/search",
            json!({"id":"s","model":"test-model","commands":{"search_query":[{"q":"test"}]},"input":[{"role":"user","content":"x"}]}),
            "output",
        ),
    ] {
        let f = Fixture::new("http-sse").await;
        inject(
            &f,
            "CREATE TRIGGER reject_success BEFORE UPDATE OF finished_at ON requests WHEN NEW.status='succeeded' BEGIN SELECT RAISE(ABORT,'fixture'); END;",
        );
        let (status, result) = f.json(path, body).await;
        assert_eq!(status, StatusCode::OK, "{path} {result}");
        assert!(!result[field].is_null());
        let ops = &f.state.operations;
        assert_eq!(ops.snapshot()["storageHealthy"], false);
        assert_eq!(ops.snapshot()["active"], 0);
        let stats = ops.statistics(Default::default()).unwrap();
        let row = &stats["records"][0];
        assert_eq!(row["modelOutcome"], "completed");
        assert_eq!(row["failureStage"], "statistics_storage");
        assert_ne!(row["status"], "running");
        assert_eq!(submitted(&f), 1);
    }
}

#[tokio::test]
async fn diagnostic_chat_recovers_missing_text_and_does_not_repeat_deltas() {
    let f = Fixture::new("http-sse").await;
    let full = response("test");
    let terminal = json!({"type":"response.completed","response":full});
    for stream in [None, Some(""), Some("ANS"), Some("ANSWER")] {
        *f.upstream.response_override.lock().unwrap() = Some(full.to_string());
        *f.upstream.event_override.lock().unwrap() = stream.map(|text| {
            let delta = json!({"type":"response.output_text.delta","delta":text});
            let done = json!({"type":"response.output_text.done","text":"ANSWER"});
            format!("data: {delta}\n\ndata: {done}\n\ndata: {terminal}\n\n")
        });
        let (status, result) = f
            .admin(
                &format!("/api/accounts/{}/chat-test", f.account),
                json!({"model":"test-model","messages":[{"role":"user","content":"hello"}]}),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        let events: Vec<Value> = result["raw"]
            .as_str()
            .unwrap()
            .lines()
            .filter_map(|s| s.strip_prefix("data: "))
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        assert_eq!(events.last().unwrap()["type"], "done", "{result}");
        assert_eq!(
            events
                .iter()
                .filter_map(|e| e["text"].as_str())
                .collect::<String>(),
            "ANSWER"
        );
    }
}

#[tokio::test]
async fn diagnostic_chat_preserves_part_order_during_terminal_recovery() {
    let f = Fixture::new("http-sse").await;
    let mut full = response("chat");
    full["output"][0]["content"] = json!([
        {"type":"output_text","text":"HELLO"},
        {"type":"output_text","text":" 世界"}
    ]);
    full["output"].as_array_mut().unwrap().push(json!({
        "type":"message","role":"assistant","content":[{"type":"output_text","text":"!"}]
    }));
    let terminal = json!({"type":"response.completed","response":full});
    for (prefix, done) in [
        ("HEL", false),
        ("HEL", true),
        ("", false),
        ("HELLO", false),
        ("WRONG", false),
    ] {
        let mut wire = String::new();
        for (i, j, delta) in [(0, 0, prefix), (1, 0, "!"), (0, 1, " 世")] {
            let event = json!({"type":"response.output_text.delta","output_index":i,"content_index":j,"delta":delta});
            wire.push_str(&format!("data: {event}\n\n"));
        }
        if done {
            for (i, text) in [(1, " 世界"), (0, "HELLO"), (0, "HELLO")] {
                let event = json!({"type":"response.output_text.done","output_index":0,"content_index":i,"text":text});
                wire.push_str(&format!("data: {event}\n\n"));
            }
        }
        wire.push_str(&format!("data: {terminal}\n\n"));
        *f.upstream.event_override.lock().unwrap() = Some(wire);
        let (s, b) = f
            .admin(
                &format!("/api/accounts/{}/chat-test", f.account),
                json!({"model":"test-model","messages":[{"role":"user","content":"hello"}]}),
            )
            .await;
        assert_eq!(s, StatusCode::OK, "{b}");
        let events: Vec<Value> = b["raw"]
            .as_str()
            .unwrap()
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        if prefix == "WRONG" {
            assert_eq!(events.last().unwrap()["type"], "error", "{b}");
            assert!(!events.iter().any(|v| v["type"] == "done"));
            continue;
        }
        assert_eq!(events.last().unwrap()["type"], "done", "{b}");
        let deltas: Vec<_> = events.iter().filter_map(|v| v["text"].as_str()).collect();
        if !prefix.is_empty() {
            assert_eq!(deltas[0], prefix);
        }
        assert_eq!(deltas.concat(), "HELLO 世界!", "{b}");
        assert_eq!(f.state.operations.snapshot()["active"], 0);
    }
}

// This process includes the test client, relay and mock server. The mock
// retains all forwarded bodies for inspection and replies only once all overlap.
async fn ten_images(conversations: usize) {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};

    let f = Fixture::new("http-sse").await;
    *f.upstream.image_barrier.lock().unwrap() =
        Some(Arc::new(tokio::sync::Barrier::new(conversations)));
    let mut seed = 13u32;
    let mut content = Vec::new();
    let mut original = 0;
    for _ in 0..10 {
        // Deterministic synthetic RGB pixels, independent of user images.
        let pixels: Vec<u8> = (0..256 * 256 * 3)
            .map(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                (seed >> 24) as u8
            })
            .collect();
        let mut png = vec![];
        PngEncoder::new(&mut png)
            .write_image(&pixels, 256, 256, ExtendedColorType::Rgb8)
            .unwrap();
        original += png.len();
        content.push(json!({"type":"input_image","image_url":format!("data:image/png;base64,{}",STANDARD.encode(png))}));
    }
    let body = Bytes::from(
        serde_json::to_vec(
            &json!({"model":"test-model","input":[{"role":"user","content":content}]}),
        )
        .unwrap(),
    );
    drop(content);
    let calls = (0..conversations).map(|_| {
        let f = &f;
        let body = body.clone();
        async move {
            let response = f
                .request("POST", "/v1/responses", body, "application/json")
                .await;
            assert_eq!(response.status(), StatusCode::OK);
            let data = to_bytes(response.into_body(), 8192).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&data).unwrap()["status"],
                "completed"
            );
        }
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        futures_util::future::join_all(calls),
    )
    .await
    .unwrap();
    assert_eq!(f.state.operations.snapshot()["active"], 0);
    assert_eq!(submitted(&f), conversations);
    eprintln!(
        "conversations={conversations} images_per_turn=10 png_bytes_per_turn={original} body_bytes_per_turn={}",
        body.len()
    );
}

#[tokio::test]
#[ignore = "synthetic relay memory measurement, one request with ten PNGs"]
async fn measure_one_ten_image_turn() {
    ten_images(1).await;
}

#[tokio::test]
#[ignore = "synthetic relay memory measurement, four concurrent requests with ten PNGs each"]
async fn measure_four_ten_image_turns() {
    ten_images(4).await;
}

#[tokio::test]
async fn connection_cut_after_complete_sse_does_not_emit_a_body_error() {
    let f = Fixture::new("http-sse").await;
    f.upstream.cut_after_terminal.store(true, Ordering::SeqCst);
    let r = f
        .request(
            "POST",
            "/v1/responses",
            json!({"model":"test-model","input":"x","stream":true}).to_string(),
            "application/json",
        )
        .await;
    let bytes = to_bytes(r.into_body(), 8192).await.unwrap();
    assert!(String::from_utf8_lossy(&bytes).contains("response.completed"));
    let stats = f.state.operations.statistics(Default::default()).unwrap();
    let row = &stats["records"][0];
    assert_eq!(row["status"], "succeeded");
    assert_eq!(row["errorCode"], "UPSTREAM_TRAILER_ERROR");
    assert_eq!(stats["summary"]["totalTokens"], 6);
    assert_eq!(submitted(&f), 1);
}

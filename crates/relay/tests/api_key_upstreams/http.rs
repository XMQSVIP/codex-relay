use super::*;

#[tokio::test]
async fn paused_key_releases_the_lease_before_http_headers_arrive() {
    let f = Fixture::new("http-sse").await;
    let access = f.state.operations.authenticate_api_key(&f.key).unwrap();
    let gate = Arc::new(HandshakeGate::default());
    *f.upstream.http_headers.lock().unwrap() = Some(gate.clone());
    let pending = f.json(
        "/v1/responses",
        json!({"model":"test-model","input":"hold headers"}),
    );
    tokio::pin!(pending);
    let timeout = std::time::Duration::from_secs(3);
    tokio::select! {
        ready = tokio::time::timeout(timeout, gate.entered.notified()) => ready.unwrap(),
        _ = &mut pending => panic!("the upstream hasn't sent headers yet"),
    }
    assert_eq!(f.state.operations.snapshot()["active"], 1);
    f.state
        .operations
        .update_api_key(
            access.key_id,
            codex_relay::operations::ApiKeyUpdate {
                revision: 1,
                state: Some("paused".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let (status, body) = tokio::time::timeout(timeout, pending).await.unwrap();
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["code"], "INVALID_API_KEY");
    assert_eq!(f.state.operations.snapshot()["active"], 0);
    gate.resume.notify_one();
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

#[tokio::test]
async fn deepseek_responses_http_keeps_root_path_instructions_and_automatic_cache_usage() {
    let f = Fixture::with_base_path("http-sse", "").await;
    let upstream = json!({
        "id":"19460ef2-58da-46c5-9510-9e7b04c47e4a","object":"response","status":"completed",
        "model":"deepseek-flash","store":false,
        "output":[
            {"type":"reasoning","content":[{"type":"reasoning_text","text":"synthetic"}]},
            {"type":"message","role":"assistant","status":"completed",
             "content":[{"type":"output_text","text":"{\"ok\":true}"}]}
        ],
        "usage":{"input_tokens":1800,"input_tokens_details":{"cached_tokens":1200},
                 "output_tokens":20,"output_tokens_details":{"reasoning_tokens":8},"total_tokens":1820}
    });
    *f.upstream.response_override.lock().unwrap() = Some(upstream.to_string());
    let body = json!({"model":"deepseek-flash","instructions":"Fixed JSON instructions",
        "input":[{"role":"user","content":"Synthetic snapshot"}],"store":false,
        "text":{"format":{"type":"json_object"}},"reasoning":{"effort":"high"}});
    let (status, output) = f.json("/v1/responses", body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{output}");
    assert_eq!(output, upstream);
    {
        let calls = f.upstream.calls.lock().unwrap();
        let call = calls.last().unwrap();
        assert_eq!(call.0, "/responses");
        assert_eq!(call.1, "Bearer upstream-test-secret");
        assert_eq!(serde_json::from_slice::<Value>(&call.2).unwrap(), body);
    }
    let stats = f.state.operations.statistics(Default::default()).unwrap();
    let row = &stats["records"][0];
    assert_eq!(row["reasoningOutputTokens"], 8);
    assert_eq!(stats["summary"]["totalTokens"], 1820);
    assert_eq!(row["cachedInputTokens"], 1200);
    assert_eq!(row["inputTokens"], 1800);
}

#[tokio::test]
async fn direct_effort_defaults_match_request_records_and_preserve_options() {
    let f = Fixture::new("http-sse").await;
    for reasoning in [
        Value::Null,
        json!({}),
        json!({"summary":"auto", "effort":null, "extra":42}),
        json!({"effort":"none", "summary":"none"}),
    ] {
        let mut body = json!({"model":"test-model","input":"x".repeat(8192),"reasoning":reasoning});
        let (status, response) = f.json("/v1/responses", body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        body["reasoning"]["effort"] = json!("low");
        let sent: Value =
            serde_json::from_slice(&f.upstream.calls.lock().unwrap().last().unwrap().2).unwrap();
        assert_eq!(sent, body);
        let data = f.state.operations.statistics(Default::default()).unwrap();
        assert_eq!(
            data["records"][0]["reasoningEffort"],
            body["reasoning"]["effort"]
        );
    }
}

#[tokio::test]
async fn direct_numeric_effort_preserves_wire_type_and_records_the_effective_identifier() {
    for effort in [json!(2048), json!("2048")] {
        let f = Fixture::new("http-sse").await;
        let body = json!({"model":"test-model","input":"x","reasoning":{"effort":effort}});
        let (status, response) = f.json("/v1/responses", body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let sent: Value =
            serde_json::from_slice(&f.upstream.calls.lock().unwrap().last().unwrap().2).unwrap();
        assert_eq!(sent, body);
        let data = f.state.operations.statistics(Default::default()).unwrap();
        assert_eq!(data["records"][0]["reasoningEffort"], "2048");
    }
}

#[tokio::test]
async fn only_responses_normalizes_none_effort_in_client_configuration() {
    let f = Fixture::new("http-sse").await;
    for (path, effort, expected) in [
        ("/v1/responses", "none", "low"),
        ("/v1/responses", "high", "high"),
        ("/v1/responses/compact", "none", "none"),
    ] {
        let mut body = json!({"model":"test-model","tool_choice":"none", "input":[
            {"role":"user","content":"none"},
            {"type":"configuration_update","reasoning":{"effort":effort}}
        ]});
        let (status, response) = f.json(path, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        body["input"][1]["reasoning"]["effort"] = json!(expected);
        let sent: Value =
            serde_json::from_slice(&f.upstream.calls.lock().unwrap().last().unwrap().2).unwrap();
        assert_eq!(sent, body);
    }
}

#[tokio::test]
async fn direct_upstream_preserves_subagent_metadata_in_request_records() {
    let f = Fixture::new("http-sse").await;
    for kind in [Some("worker"), None] {
        let mut request = json!({"model":"test-model","input":"hello"});
        if let Some(kind) = kind {
            request["client_metadata"] = json!({"x-openai-subagent":kind});
        }
        let response = f
            .request(
                "POST",
                "/v1/responses",
                request.to_string(),
                "application/json",
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let id = response.headers()["x-request-id"]
            .to_str()
            .unwrap()
            .to_owned();
        to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let records = f.state.operations.statistics(Default::default()).unwrap();
        let row = records["records"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == id)
            .unwrap();
        assert_eq!(row["subagentKind"], json!(kind));
        assert_eq!(row["endpoint"], "/v1/responses");
        assert_eq!(row["clientTransport"], "http");
        assert_eq!(row["upstreamTransport"], "http");
    }
}

#[tokio::test]
async fn request_monitor_marks_only_explicit_compaction() {
    let f = Fixture::new("http-sse").await;
    for (path, input, action) in [
        ("/v1/responses/compact", json!([]), "responses.compact"),
        (
            "/v1/responses",
            json!([{"role":"user","content":"history"},{"type":"compaction_trigger"}]),
            "responses.compact",
        ),
        (
            "/v1/responses",
            json!([{"type":"compaction","encrypted_content":"opaque"},
                {"role":"user","content":"continue after compaction_trigger"}]),
            "responses",
        ),
    ] {
        let response = f
            .request(
                "POST",
                path,
                json!({"model":"test-model","input":input}).to_string(),
                "application/json",
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let id = response.headers()["x-request-id"]
            .to_str()
            .unwrap()
            .to_owned();
        to_bytes(response.into_body(), 65536).await.unwrap();
        let stats = f.state.operations.statistics(Default::default()).unwrap();
        let row = stats["records"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == id)
            .unwrap();
        assert_eq!(row["action"], action);
        assert_eq!(row["endpoint"], path);
    }
}

#[tokio::test]
async fn sse_compact_and_image_multipart_are_forwarded() {
    let f = Fixture::new("http-sse").await;
    let r = f
        .request(
            "POST",
            "/v1/responses",
            json!({"model":"test-model","input":"x","stream":true}).to_string(),
            "application/json",
        )
        .await;
    assert_eq!(r.headers()["x-upstream-extension"], "yes");
    let bytes = to_bytes(r.into_body(), 65536).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(text.starts_with("event: vendor.extension\n"));
    assert!(text.contains("upstream_extension"));
    let (s, v) = f
        .json(
            "/v1/responses/compact",
            json!({"model":"test-model","input":[],"custom":1}),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["object"], "response.compaction");
    let (s, v) = f
        .json(
            "/v1/images/generations",
            json!({"model":"test-model","prompt":"x","vendor":2}),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["vendor"], true);
    let multipart = "--boundary\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ntest-model\r\n--boundary\r\nContent-Disposition: form-data; name=\"image\"; filename=\"x.png\"\r\nContent-Type: image/png\r\n\r\nFAKE_IMAGE\r\n--boundary--\r\n";
    let r = f
        .request(
            "POST",
            "/v1/images/edits",
            multipart,
            "multipart/form-data; boundary=boundary",
        )
        .await;
    assert_eq!(r.status(), StatusCode::OK);
    let _ = to_bytes(r.into_body(), 4096).await.unwrap();
    assert_eq!(
        f.upstream.calls.lock().unwrap().last().unwrap().2,
        multipart
    );
    let stats = f
        .state
        .operations
        .statistics(StatsQuery::default())
        .unwrap();
    assert_eq!(stats["summary"]["total"], 5); // activation discovery + four inference requests
}

#[tokio::test]
async fn direct_responses_reject_expanded_bodies_before_route_admission() {
    let f = Fixture::new("http-sse").await;
    let ops = &f.state.operations;
    let calls_before = f.upstream.calls.lock().unwrap().len(); // activation reads /models
    ops.set_request_body_limit(f.revision(), 1).unwrap();
    let data = json!({"model":"test-model","input":"x".repeat(1024*1024)}).to_string();
    let bytes = zstd::stream::encode_all(data.as_bytes(), 1).unwrap();
    for path in ["/v1/responses", "/v1/responses/compact"] {
        let response = f
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(path)
                    .header("host", "127.0.0.1:4317")
                    .header("authorization", format!("Bearer {}", f.key))
                    .header("content-type", "application/json")
                    .header("content-encoding", "zstd")
                    .body(Body::from(bytes.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }
    assert_eq!(f.upstream.calls.lock().unwrap().len(), calls_before);
    assert_eq!(ops.snapshot()["active"], 0);
}

#[tokio::test]
async fn direct_json_media_types_and_encodings_match_native_ingress_validation() {
    use std::io::Write;
    let f = Fixture::new("http-sse").await;
    let value = json!({"model":"test-model","input":"fixture"});
    let original = value.to_string();
    let mut expected = value.clone();
    expected["reasoning"]["effort"] = json!("low");
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gzip.write_all(original.as_bytes()).unwrap();
    let compressed = gzip.finish().unwrap();
    for content_type in [
        "Application/JSON",
        "Application/Vnd.Vendor+JSON; charset=UTF-8",
    ] {
        let response = f
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/responses")
                    .header("host", "127.0.0.1:4317")
                    .header("authorization", format!("Bearer {}", f.key))
                    .header("content-type", content_type)
                    .header("content-encoding", "GZIP")
                    .body(Body::from(compressed.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{content_type}");
        to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&f.upstream.calls.lock().unwrap().last().unwrap().2)
                .unwrap(),
            expected
        );
    }
    let calls = f.upstream.calls.lock().unwrap().len();
    for content_type in ["text/vendor+json", "application/jsonp"] {
        let response = f
            .request("POST", "/v1/responses", original.clone(), content_type)
            .await;
        assert_eq!(
            response.status(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "{content_type}"
        );
    }
    for encodings in [
        vec!["identity", "identity"],
        vec!["gzip", "identity"],
        vec!["gzip, identity"],
    ] {
        let mut request = Request::builder()
            .method("POST")
            .uri("/v1/responses")
            .header("host", "127.0.0.1:4317")
            .header("authorization", format!("Bearer {}", f.key))
            .header("content-type", "application/json");
        for encoding in encodings {
            request = request.header("content-encoding", encoding);
        }
        let response = f
            .app
            .clone()
            .oneshot(request.body(Body::from(original.clone())).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let response = f
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("host", "127.0.0.1:4317")
                .header("authorization", format!("Bearer {}", f.key))
                .header("content-type", "application/json")
                .header(
                    "content-encoding",
                    axum::http::HeaderValue::from_bytes(&[0xff]).unwrap(),
                )
                .body(Body::from(original))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(
        f.upstream.calls.lock().unwrap().len(),
        calls,
        "invalid encodings must be rejected before dispatch"
    );
    assert_eq!(f.state.operations.snapshot()["active"], 0);
}

#[tokio::test]
async fn malformed_successful_http_response_is_forwarded_but_recorded_as_failed() {
    let f = Fixture::new("http-sse").await;
    let original = "{\"id\":\"truncated";
    *f.upstream.response_override.lock().unwrap() = Some(original.into());
    let response = f
        .request(
            "POST",
            "/v1/responses",
            json!({"model":"test-model","input":"fixture"}).to_string(),
            "application/json",
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let id = response.headers()["x-request-id"]
        .to_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        to_bytes(response.into_body(), 1024).await.unwrap(),
        original
    );
    let stats = f.state.operations.statistics(Default::default()).unwrap();
    let row = stats["records"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .unwrap();
    assert_eq!(row["status"], "failed");
    assert_eq!(row["errorCode"], "UPSTREAM_INVALID_RESPONSE");
    assert_eq!(f.state.operations.snapshot()["active"], 0);
}

#[tokio::test]
async fn all_direct_ingress_paths_reject_ambiguous_encodings_before_dispatch() {
    let f = Fixture::new("http-sse").await;
    let before = f.upstream.calls.lock().unwrap().len();
    for path in [
        "/v1/responses",
        "/v1/responses/compact",
        "/v1/alpha/search",
        "/v1/images/generations",
        "/v1/images/edits",
    ] {
        for encodings in [
            vec![b"identity".as_slice(), b"gzip"],
            vec![b"\xff".as_slice()],
            vec![b"identity,gzip".as_slice()],
        ] {
            let mut request = Request::builder()
                .method("POST")
                .uri(path)
                .header("host", "127.0.0.1:4317")
                .header("authorization", format!("Bearer {}", f.key))
                .header("content-type", "application/json");
            for encoding in encodings {
                request = request.header(
                    "content-encoding",
                    axum::http::HeaderValue::from_bytes(encoding).unwrap(),
                );
            }
            let response = f.app.clone().oneshot(request.body(Body::from(json!({"model":"test-model","id":"s","input":"x","commands":{},"prompt":"x"}).to_string())).unwrap()).await.unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "{path}"
            );
            let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&bytes).unwrap()["error"]["code"],
                "UNSUPPORTED_MEDIA_TYPE"
            );
        }
    }
    let multipart = "--fixture\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ntest-model\r\n--fixture--\r\n";
    for encoding in ["gzip", "br", "identity,gzip"] {
        let response = f
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/images/edits")
                    .header("host", "127.0.0.1:4317")
                    .header("authorization", format!("Bearer {}", f.key))
                    .header("content-type", "multipart/form-data; boundary=fixture")
                    .header("content-encoding", encoding)
                    .body(Body::from(multipart))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    assert_eq!(f.upstream.calls.lock().unwrap().len(), before);
    assert_eq!(f.state.operations.snapshot()["active"], 0);
}

#[tokio::test]
async fn schema_examples_are_not_capability_requests() {
    let f = Fixture::new("http-sse").await;
    let (status, settings) = f
        .admin(
            &format!("/api/accounts/{}/features", f.account),
            json!({"revision":f.revision(),"disabledFeatures":["webSearch"]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{settings}");
    let base = json!({"model":"test-model","input":"return a typed object","text":{"format":{"type":"json_schema","name":"example","schema":{"type":"object","properties":{"type":{"type":"string"}},"default":{"type":"ordinary-data"}}}}});
    let (status, response) = f.json("/v1/responses", base.clone()).await;
    assert_eq!(status, StatusCode::OK, "baseline: {response}");
    let mut body = base;
    body["text"]["format"]["schema"]["default"]["type"] = json!("web_search");
    let (status, response) = f.json("/v1/responses", body).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "schema example must remain data: {response}"
    );
    for body in [
        json!({"model":"test-model","input":"search","tools":[{"type":"web_search"}]}),
        json!({"model":"test-model","input":[{"type":"additional_tools","tools":[{"type":"web_search"}]}]}),
    ] {
        let (status, response) = f.json("/v1/responses", body).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response["error"]["code"], "CAPABILITY_UNAVAILABLE");
    }
}

#[tokio::test]
async fn direct_audio_policy_applies_to_recordings_and_video_tool_results() {
    let f = Fixture::new("http-sse").await;
    let (status, _) = f
        .admin(
            &format!("/api/accounts/{}/features", f.account),
            json!({"revision":f.revision(),"disabledFeatures":["audioInput"]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let audio = json!({"type":"input_audio","audio_url":"data:audio/wav;base64,AAAA"});
    for item in [
        json!({"role":"user","content":[audio]}),
        json!({"type":"function_call_output","call_id":"v","output":[{"type":"input_image","image_url":"data:image/jpeg;base64,AAAA"},audio]}),
        json!({"type":"custom_tool_call_output","call_id":"v","output":[audio]}),
        json!({"type":"video_read_call_output","execution":"client","call_id":"v","status":"completed",
            "output":{"audio":{"audio_url":audio["audio_url"],"start_seconds":0}}}),
        json!({"role":"user","content":[{"type":"input_video_reference","execution":"server","file_id":"file-a"}]}),
    ] {
        let (status, response) = f
            .json(
                "/v1/responses",
                json!({"model":"test-model","input":[item]}),
            )
            .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response["error"]["code"], "CAPABILITY_UNAVAILABLE");
    }
    assert!(
        f.upstream
            .calls
            .lock()
            .unwrap()
            .iter()
            .all(|(path, _, _)| path.ends_with("/models"))
    );
    assert_eq!(f.state.operations.snapshot()["active"], 0);
}

#[tokio::test]
async fn direct_json_reuses_original_wire_bytes_and_preserves_large_images_on_conversion() {
    let image = format!("data:image/png;base64,{}", "QUJD".repeat(4096));
    let audio = format!("data:audio/wav;base64,{}", "QUJD".repeat(4096));
    let video = format!("data:video/mp4;base64,{}", "QUJD".repeat(4096));
    let text = "测试正文".repeat(2048);
    let content = json!([{"type":"input_image","image_url":image},{"type":"input_text","text":text},
            {"type":"input_audio","audio_url":audio},{"type":"input_video","video_url":video}]);
    let input = json!([{"role":"user","content":content}]);
    let wire =
        format!(" {{ \"model\" : \"test-model\", \"input\": {input}, \"vendor\": 1.2300 }}\n");
    for mode in [
        "original",
        "implicit",
        "compact",
        "mapped",
        "fast",
        "websocket",
        "fallback",
    ] {
        let explicit = matches!(mode, "original" | "fallback");
        let wire = if explicit {
            wire.replacen('{', r#"{"reasoning":{"effort":"high"},"#, 1)
        } else {
            wire.clone()
        };
        let ws = matches!(mode, "websocket" | "fallback");
        let f = Fixture::new(if ws { "ws-first" } else { "http-sse" }).await;
        if mode == "fallback" {
            f.upstream.ws_status.store(404, Ordering::SeqCst);
        }
        if mode == "mapped" {
            let (s,b)=f.admin("/api/settings/model-mappings",json!({"revision":f.revision(),"modelMappings":[{"source":"test-model","target":"alias"}]})).await;
            assert_eq!(s, StatusCode::OK, "{b}");
        }
        if mode == "fast" {
            let id = f
                .state
                .operations
                .authenticate_api_key(&f.key)
                .unwrap()
                .key_id;
            let (s, b) = f
                .admin(
                    &format!("/api/api-keys/{id}"),
                    json!({"revision":1,"fastMode":true}),
                )
                .await;
            assert_eq!(s, StatusCode::OK, "{b}");
        }
        let path = if mode == "compact" {
            "/v1/responses/compact"
        } else {
            "/v1/responses"
        };
        let response = f
            .request("POST", path, wire.clone(), "application/json")
            .await;
        assert_eq!(response.status(), StatusCode::OK, "{mode}");
        let _ = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        let calls = f.upstream.calls.lock().unwrap();
        let mut sent = calls
            .iter()
            .filter(|(path, _, _)| !path.ends_with("/models"));
        let (target, _, bytes) = sent.next().unwrap();
        assert!(sent.next().is_none(), "duplicate submission for {mode}");
        if explicit || mode == "compact" {
            assert_eq!(&bytes[..], wire.as_bytes(), "wire bytes changed for {mode}");
        }
        let v: Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(
            v["model"],
            if mode == "mapped" {
                "alias"
            } else {
                "test-model"
            }
        );
        if mode == "compact" {
            assert!(v.get("reasoning").is_none());
        } else {
            assert_eq!(
                v["reasoning"]["effort"],
                if explicit { "high" } else { "low" },
                "{mode}"
            );
        }
        assert_eq!(v["input"], input, "{mode}");
        assert_eq!(v["vendor"], 1.23);
        if mode == "fast" {
            assert_eq!(v["service_tier"], "fast");
        }
        if mode == "websocket" {
            assert_eq!(target, "ws");
            assert_eq!(v["type"], "response.create");
        }
    }
}

#[tokio::test]
async fn direct_wire_expands_only_owned_file_ids_and_checks_the_media_policy() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let f = Fixture::new("http-sse").await;
    let png = "iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAIAAACQkWg2AAAAFUlEQVR4nGNgYPhPIhrVMKph2GoAAJLb/wFh5Z4RAAAAAElFTkSuQmCC";
    let mut data=b"--demo\r\nContent-Disposition: form-data; name=\"purpose\"\r\n\r\nvision\r\n--demo\r\nContent-Disposition: form-data; name=\"file\"; filename=\"sample.png\"\r\nContent-Type: image/png\r\n\r\n".to_vec();
    data.extend(STANDARD.decode(png).unwrap());
    data.extend(b"\r\n--demo--\r\n");
    let r = f
        .request(
            "POST",
            "/v1/files",
            data,
            "multipart/form-data; boundary=demo",
        )
        .await;
    assert_eq!(r.status(), StatusCode::OK);
    let meta: Value =
        serde_json::from_slice(&to_bytes(r.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(meta["purpose"], "vision");
    let body = json!({"model":"test-model","input":[{"role":"user","content":[{"type":"input_image","file_id":meta["id"]}]}]});
    let (status, result) = f.json("/v1/responses", body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let wire: Value =
        serde_json::from_slice(&f.upstream.calls.lock().unwrap().last().unwrap().2).unwrap();
    assert_eq!(
        wire["input"][0]["content"][0],
        json!({"type":"input_image","image_url":format!("data:image/png;base64,{png}")})
    );
    let (status, _) = f
        .admin(
            &format!("/api/accounts/{}/features", f.account),
            json!({"revision":f.revision(),"disabledFeatures":["imageInput"]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, error) = f.json("/v1/responses", body.clone()).await;
    assert_eq!(error["error"]["code"], "CAPABILITY_UNAVAILABLE");
    let path = format!("/v1/files/{}", meta["id"].as_str().unwrap());
    assert_eq!(
        f.request("DELETE", &path, Body::empty(), "application/json")
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(f.json("/v1/responses", body).await.0, StatusCode::NOT_FOUND);
}

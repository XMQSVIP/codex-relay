use super::*;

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
    assert_eq!(row["cachedInputTokens"], 1200);
    assert_eq!(row["inputTokens"], 1800);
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
async fn direct_json_media_types_and_encodings_match_native_ingress_validation() {
    use std::io::Write;
    let f = Fixture::new("http-sse").await;
    let value = json!({"model":"test-model","input":"fixture"});
    let original = value.to_string();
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
            value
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

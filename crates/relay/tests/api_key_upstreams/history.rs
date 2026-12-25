use super::*;

#[tokio::test]
async fn context_management_and_compaction_preserve_upstream_semantics() {
    for transport in ["http-sse", "ws-first"] {
        for stream in [false, true] {
            let f = Fixture::new(transport).await;
            let policy = json!([{"type":"compaction","compact_threshold":200000}]);
            let request = json!({"model":"test-model","input":"hello","stream":stream,
                "store":false,"context_management":policy});
            let response = f
                .request(
                    "POST",
                    "/v1/responses",
                    request.to_string(),
                    "application/json",
                )
                .await;
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
            let response: Value = if stream {
                let text = std::str::from_utf8(&bytes).unwrap();
                let events = text
                    .lines()
                    .filter_map(|line| line.strip_prefix("data: "))
                    .map(|line| serde_json::from_str::<Value>(line).unwrap())
                    .collect::<Vec<_>>();
                let item = events
                    .iter()
                    .find(|e| e["type"] == "response.output_item.done")
                    .unwrap();
                assert_eq!(item["item"]["type"], "compaction");
                let terminal = events
                    .iter()
                    .find(|e| e["type"] == "response.completed")
                    .unwrap();
                assert_eq!(item["item"], terminal["response"]["output"][0]);
                terminal["response"].clone()
            } else {
                serde_json::from_slice(&bytes).unwrap()
            };
            let item = &response["output"][0];
            assert_eq!(item["type"], "compaction");
            assert_eq!(item["vendor_compaction"]["kept"], true);
            assert_eq!(
                item["encrypted_content"],
                format!("synthetic-opaque-{}", response["id"].as_str().unwrap())
            );
            let captured: Value =
                serde_json::from_slice(&f.upstream.calls.lock().unwrap().last().unwrap().2)
                    .unwrap();
            assert_eq!(captured["context_management"], policy);
            assert_eq!(captured["store"], false);
            // A stateless caller can drop the pre-compaction history and replay
            // the opaque output. The relay must retain its account binding.
            let input = json!([item,{"role":"user","content":"continue"}]);
            let (status, _) = f
                .json(
                    "/v1/responses",
                    json!({"model":"test-model","input":input,"context_management":policy}),
                )
                .await;
            assert_eq!(status, StatusCode::OK);
            let captured: Value =
                serde_json::from_slice(&f.upstream.calls.lock().unwrap().last().unwrap().2)
                    .unwrap();
            assert_eq!(captured["input"], input);
            assert_eq!(captured["context_management"], policy);
        }
    }
}

#[tokio::test]
async fn response_ownership_retrieval_deletion_and_reload() {
    let f = Fixture::new("http-sse").await;
    let (_, v) = f
        .json(
            "/v1/responses",
            json!({"model":"test-model","input":"first","store":true}),
        )
        .await;
    let id = v["id"].as_str().unwrap();
    let key = f
        .state
        .operations
        .create_api_key(
            serde_json::from_value::<ApiKeyCreate>(
                json!({"name":"other caller","groupId":DEFAULT_GROUP}),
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
                .uri("/v1/responses")
                .header("host", "127.0.0.1:4317")
                .header("authorization", format!("Bearer {key}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"model":"test-model","input":"foreign","previous_response_id":id})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let r = f
        .request(
            "GET",
            &format!("/v1/responses/{id}"),
            Body::empty(),
            "application/json",
        )
        .await;
    assert_eq!(r.status(), StatusCode::OK);
    let _ = to_bytes(r.into_body(), 4096).await.unwrap();
    assert!(
        f.upstream
            .calls
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .0
            .ends_with(id)
    );
    let r = f
        .request(
            "DELETE",
            &format!("/v1/responses/{id}"),
            Body::empty(),
            "application/json",
        )
        .await;
    assert_eq!(r.status(), StatusCode::OK);
    let _ = to_bytes(r.into_body(), 4096).await.unwrap();
    let r = f
        .request(
            "GET",
            &format!("/v1/responses/{id}"),
            Body::empty(),
            "application/json",
        )
        .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let profiles = codex_relay::profiles::Profiles::open(f._root.path().join("accounts"))
        .await
        .unwrap();
    let view = serde_json::to_value(profiles.list().await).unwrap();
    assert_eq!(view[0]["source"], "api-key");
    assert_eq!(view[0]["upstream"]["baseUrl"], f.base);
    assert!(view[0]["pid"].is_null());
}

#[tokio::test]
async fn response_retrieval_preserves_queries_and_safe_headers_without_changing_ownership() {
    let f = Fixture::new("http-sse").await;
    let (status, response) = f
        .json(
            "/v1/responses",
            json!({"model":"test-model","input":"first","store":true}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let id = response["id"].as_str().unwrap();
    let query = "stream=true&starting_after=7&include%5B%5D=reasoning.encrypted_content&vendor=a%2Fb+z&vendor=c";
    let foreign_key = f
        .state
        .operations
        .create_api_key(
            serde_json::from_value::<ApiKeyCreate>(
                json!({"name":"other retrieval caller","groupId":DEFAULT_GROUP}),
            )
            .unwrap(),
        )
        .unwrap()
        .secret;
    let foreign = f
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/v1/responses/{id}?{query}"))
                .header("host", "127.0.0.1:4317")
                .header("authorization", format!("Bearer {foreign_key}"))
                .header("accept", "text/event-stream")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(foreign.status(), StatusCode::NOT_FOUND);
    assert!(f.upstream.retrievals.lock().unwrap().is_empty());

    for (index, (method, query, accept)) in [
        ("GET", query, "text/event-stream"),
        ("DELETE", "vendor=delete%2Foption", "application/json"),
    ]
    .into_iter()
    .enumerate()
    {
        let response = f
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(format!("/v1/responses/{id}?{query}"))
                    .header("host", "127.0.0.1:4317")
                    .header("authorization", format!("Bearer {}", f.key))
                    .header("accept", accept)
                    .header("x-vendor-retrieval", "preserved")
                    .header("cookie", "local-secret")
                    .header("x-api-key", "client-secret")
                    .header("connection", "x-private-hop")
                    .header("x-private-hop", "local-only")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        if method == "GET" {
            assert_eq!(response.headers()["content-type"], "text/event-stream");
        }
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        if method == "GET" {
            assert!(String::from_utf8_lossy(&body).contains("response.completed"));
        }
        let captured = f.upstream.retrievals.lock().unwrap();
        assert_eq!(captured.len(), index + 1);
        let last = captured.last().unwrap();
        assert_eq!(last.method.as_str(), method);
        assert_eq!(last.target, format!("/prefix/v1/responses/{id}?{query}"));
        assert_eq!(last.headers["accept"], accept);
        assert_eq!(last.headers["x-vendor-retrieval"], "preserved");
        assert_eq!(last.headers["authorization"], "Bearer upstream-test-secret");
        for name in ["cookie", "x-api-key", "connection", "x-private-hop"] {
            assert!(!last.headers.contains_key(name), "{name}");
        }
    }
    let deleted = f
        .request(
            "GET",
            &format!("/v1/responses/{id}?{query}"),
            Body::empty(),
            "application/json",
        )
        .await;
    assert_eq!(deleted.status(), StatusCode::NOT_FOUND);
    assert_eq!(f.upstream.retrievals.lock().unwrap().len(), 2);
    let stats = f.state.operations.statistics(Default::default()).unwrap();
    assert_eq!(stats["summary"]["inferenceRequests"], 1);
    assert_eq!(stats["summary"]["totalTokens"], 6);
    let lookup = stats["records"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["action"] == "responses.retrieve")
        .unwrap();
    assert_eq!(lookup["upstreamTransport"], "sse");
    assert_eq!(lookup["clientTransport"], "sse");
    assert!(lookup["inputTokens"].is_null());
}

#[tokio::test]
async fn history_effort_is_recorded_without_rewriting_direct_upstream_payload() {
    let f = Fixture::new("http-sse").await;
    for (context, last, expected) in [
        (json!("all_turns"), "high", "high"),
        (json!("all_turns"), "persistent", "persistent"),
        (Value::Null, "high", "low"),
    ] {
        let body = json!({"model":"test-model","reasoning":{"effort":"low","context":context},"input":[
            {"role":"user","content":"synthetic prompt"},
            {"type":"configuration_update","reasoning":{"effort":"medium"}},
            {"type":"configuration_update","reasoning":{"effort":last}}
        ]});
        let (status, response) = f.json("/v1/responses", body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let data = f.state.operations.statistics(Default::default()).unwrap();
        assert_eq!(data["records"][0]["reasoningEffort"], expected);
        let calls = f.upstream.calls.lock().unwrap();
        let wire = &calls
            .iter()
            .rev()
            .find(|call| call.0.ends_with("/responses"))
            .unwrap()
            .2;
        let forwarded: Value = serde_json::from_slice(wire).unwrap();
        assert_eq!(forwarded["reasoning"], body["reasoning"]);
        assert_eq!(forwarded["input"], body["input"]);
    }
}

async fn replace_paused_account(f: &Fixture, transport: &str) -> String {
    let (status, second) = f.admin("/api/accounts", json!({"name":"available","source":"api-key","upstream":{"baseUrl":f.base,"apiKey":"upstream-test-secret","transport":transport}})).await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
    let (status, value) = f
        .admin(
            &format!(
                "/api/accounts/{}/activation",
                second["id"].as_str().unwrap()
            ),
            json!({"revision":f.revision(),"enabled":true}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{value}");
    let (status, value) = f
        .admin(
            &format!("/api/accounts/{}/activation", f.account),
            json!({"revision":f.revision(),"enabled":false}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{value}");
    second["id"].as_str().unwrap().to_owned()
}

fn latest_account(f: &Fixture) -> Value {
    f.state.operations.statistics(Default::default()).unwrap()["records"][0]["accountId"].clone()
}

#[tokio::test]
async fn paused_account_releases_inline_compaction_but_not_references() {
    for transport in ["http-sse", "ws-first"] {
        let f = Fixture::new(transport).await;
        let (status, first) = f.json("/v1/responses",json!({
            "model":"test-model", "input":"start", "context_management":[{"type":"compaction","compact_threshold":200000}]
        })).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let item = &first["output"][0];
        assert!(item["encrypted_content"].is_string());
        let replacement = replace_paused_account(&f, transport).await;
        let history = json!([item, {"role":"user","content":"continue"}]);
        let input = json!({"model":"test-model","input":history});
        let before = f.upstream.calls.lock().unwrap().len();
        let (status, error) = f
            .json(
                "/v1/responses",
                json!({
                    "model":"test-model", "previous_response_id":first["id"], "input":"next"
                }),
            )
            .await;
        assert!(!status.is_success(), "{error}");
        assert_eq!(f.upstream.calls.lock().unwrap().len(), before);
        let (status, response) = f.json("/v1/responses", input.clone()).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        {
            let calls = f.upstream.calls.lock().unwrap();
            assert_eq!(calls.len(), before + 1);
            let wire: Value = serde_json::from_slice(&calls.last().unwrap().2).unwrap();
            assert_eq!(wire["input"], history);
        }
        // The opaque input is now accepted on the replacement. Its old
        // server-side item ID still cannot be resolved there.
        let (status, error) = f
            .json(
                "/v1/responses",
                json!({
                    "model":"test-model", "input":[{"type":"item_reference", "id":item["id"]}]
                }),
            )
            .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{error}");
        assert_eq!(f.upstream.calls.lock().unwrap().len(), before + 1);
        f.activate().await;
        let (status, response) = f.json("/v1/responses", input).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(latest_account(&f), replacement);
        assert_eq!(f.state.operations.snapshot()["active"], 0);
    }
}

#[tokio::test]
async fn only_paired_tools_can_move_and_a_failed_turn_does_not_steal_the_binding() {
    let f = Fixture::new("http-sse").await;
    let call = json!({"type":"function_call","id":"fc_first","call_id":"lookup","name":"lookup","arguments":"{}"});
    let reasoning =
        json!({"type":"reasoning","id":"rs_first","encrypted_content":"opaque","summary":[]});
    *f.upstream.response_override.lock().unwrap() = Some(json!({
        "object":"response","model":"test-model","id":"original","status":"completed","output":[reasoning, call]
    }).to_string());
    let (status, first) = f
        .json(
            "/v1/responses",
            json!({"model":"test-model","input":"start"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let replacement = replace_paused_account(&f, "http-sse").await;
    let before = f.upstream.calls.lock().unwrap().len();
    for items in [
        json!([call]),
        json!([reasoning, {"type":"item_reference","id":"fc_first"}]),
    ] {
        let (status, error) = f
            .json("/v1/responses", json!({"model":"test-model","input":items}))
            .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{error}");
    }
    assert_eq!(f.upstream.calls.lock().unwrap().len(), before);
    let input = json!({"model":"test-model","input":[reasoning,call,{"type":"function_call_output","call_id":"lookup","output":"done"}]});
    *f.upstream.response_override.lock().unwrap() = Some(json!({
        "object":"response","model":"test-model","id":"rejected","status":"failed","output":[],"error":{"code":"invalid_request_error","message":"rejected"}
    }).to_string());
    let (_, failure) = f.json("/v1/responses", input.clone()).await;
    assert_eq!(failure["status"], "failed", "{failure}");
    assert_eq!(f.upstream.calls.lock().unwrap().len(), before + 1);
    *f.upstream.response_override.lock().unwrap() = None;
    f.activate().await;
    let (status, response) = f.json("/v1/responses", input.clone()).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(latest_account(&f), f.account);
    let (status, _) = f
        .admin(
            &format!("/api/accounts/{}/activation", f.account),
            json!({"revision":f.revision(),"enabled":false}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    for _ in 0..2 {
        let (status, response) = f.json("/v1/responses", input.clone()).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(latest_account(&f), replacement);
    }
    assert_eq!(f.state.operations.snapshot()["active"], 0);
}

#[tokio::test]
async fn complete_text_history_can_use_another_account_when_its_original_is_disabled() {
    for transport in ["http-sse", "ws-first"] {
        let f = Fixture::new(transport).await;
        let (status, first) = f
            .json(
                "/v1/responses",
                json!({"model":"test-model","input":"plain-history-fixture"}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{first}");
        replace_paused_account(&f, transport).await;
        let mut history = vec![json!({"role":"user","content":"plain-history-fixture"})];
        history.extend(first["output"].as_array().unwrap().clone());
        history.push(json!({"role":"user","content":"continue"}));
        let (status, result) = f
            .json(
                "/v1/responses",
                json!({"model":"test-model","input":history}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{result}");
        assert_eq!(f.state.operations.snapshot()["active"], 0);
    }
}

#[tokio::test]
async fn encrypted_history_is_routed_after_account_recreation_and_bound_on_success() {
    for transport in ["http-sse", "ws-first"] {
        for stream in [false, true] {
            let mut f = Fixture::new(transport).await;
            let (status, compacted) = f
                .json(
                    "/v1/responses/compact",
                    json!({"model":"test-model","input":[]}),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{compacted}");
            let old_account = f.account.clone();
            let (status, deleted) = f
                .admin(
                    "/api/accounts/batch",
                    json!({
                        "revision":f.revision(),"action":"delete","accountIds":[old_account]
                    }),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{deleted}");
            assert_eq!(deleted["status"], "completed");
            assert_eq!(f.state.responses.snapshot()["count"], 0);
            let (status, restored) = f
                .admin(
                    "/api/accounts",
                    json!({
                        "name":"restored","source":"api-key","upstream":{
                            "baseUrl":f.base,"apiKey":"upstream-test-secret","transport":transport
                        }
                    }),
                )
                .await;
            assert_eq!(status, StatusCode::CREATED, "{restored}");
            f.account = restored["id"].as_str().unwrap().into();
            assert_ne!(f.account, old_account);
            f.activate().await;
            let mut history = compacted["output"].as_array().unwrap().clone();
            history.push(json!({"role":"user","content":"continue after restore"}));
            let input = json!({"model":"test-model","input":history,"stream":stream});
            let calls_before = f.upstream.calls.lock().unwrap().len();
            let result = f
                .request(
                    "POST",
                    "/v1/responses",
                    input.to_string(),
                    "application/json",
                )
                .await;
            assert_eq!(result.status(), StatusCode::OK);
            let bytes = to_bytes(result.into_body(), 1024 * 1024).await.unwrap();
            if stream {
                assert!(
                    String::from_utf8(bytes.to_vec())
                        .unwrap()
                        .contains("response.completed")
                );
            } else {
                let response: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(response["status"], "completed");
            }
            {
                let calls = f.upstream.calls.lock().unwrap();
                assert_eq!(calls.len(), calls_before + 1);
                let forwarded: Value = serde_json::from_slice(&calls.last().unwrap().2).unwrap();
                assert_eq!(forwarded["input"], input["input"]);
            }
            assert_eq!(f.state.operations.snapshot()["active"], 0);
            // The empty output supplies no new route hint: the accepted opaque
            // input itself must now be bound, including for SSE/WS responses.
            assert!(f.state.responses.snapshot()["count"].as_u64().unwrap() > 0);
            let (status, changed) = f
                .admin(
                    &format!("/api/accounts/{}/upstream", f.account),
                    json!({
                        "revision":f.revision(),"baseUrl":f.base,"apiKey":"changed-secret"
                    }),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{changed}");
            let calls_before = f.upstream.calls.lock().unwrap().len();
            let (status, error) = f.json("/v1/responses", input).await;
            assert_eq!(status, StatusCode::CONFLICT, "{error}");
            assert_eq!(error["error"]["code"], "RESPONSE_CHAIN_MISMATCH");
            assert_eq!(f.upstream.calls.lock().unwrap().len(), calls_before);
        }
    }
}

#[tokio::test]
async fn rejected_unbound_history_is_not_bound_or_replayed() {
    let f = Fixture::new("http-sse").await;
    let (status, error) = f.json("/v1/responses", json!({
        "model":"error-429","input":[{"type":"compaction","encrypted_content":"orphaned-history"}]
    })).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{error}");
    assert_eq!(error["error"]["code"], "upstream_exact");
    let calls = f.upstream.calls.lock().unwrap();
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.0.ends_with("/responses"))
            .count(),
        1,
        "upstream paths: {:?}",
        calls.iter().map(|call| call.0.as_str()).collect::<Vec<_>>()
    );
    assert_eq!(f.state.responses.snapshot()["count"], 0);
    assert_eq!(f.state.operations.snapshot()["active"], 0);
}

#[tokio::test]
async fn encrypted_history_retains_account_binding_until_configuration_changes() {
    let f = Fixture::new("http-sse").await;
    let (s, compacted) = f
        .json(
            "/v1/responses/compact",
            json!({"model":"test-model","input":[]}),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let continuation = json!({"model":"test-model","input":compacted["output"]});
    let (s, _) = f.json("/v1/responses", continuation.clone()).await;
    assert_eq!(s, StatusCode::OK);
    let (s, v) = f
        .admin(
            &format!("/api/accounts/{}/upstream", f.account),
            json!({"revision":f.revision(),"baseUrl":f.base,"apiKey":"changed-secret"}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let calls = f.upstream.calls.lock().unwrap().len();
    let (s, _) = f.json("/v1/responses", continuation).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_eq!(f.upstream.calls.lock().unwrap().len(), calls);
}

async fn read_saved(f: &Fixture, method: &str, id: &str) -> Value {
    let response = f
        .request(
            method,
            &format!("/v1/responses/{id}"),
            Body::empty(),
            "application/json",
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_slice(&to_bytes(response.into_body(), 8192).await.unwrap()).unwrap()
}

#[tokio::test]
async fn repeated_retrieval_and_delete_have_separate_journal_rows_and_no_model_usage() {
    let f = Fixture::new("http-sse").await;
    let (status, v) = f
        .json(
            "/v1/responses",
            json!({"model":"test-model","input":"hello","store":true}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let id = v["id"].as_str().unwrap();
    let ops = &f.state.operations;
    let key = ops.authenticate_api_key(&f.key).unwrap();
    *f.upstream.response_override.lock().unwrap() = Some(v.to_string());
    for method in ["GET", "GET", "DELETE"] {
        assert_eq!(read_saved(&f, method, id).await, v);
    }
    let stats = ops.statistics(StatsQuery::default()).unwrap();
    assert_eq!(stats["summary"]["inferenceRequests"], 1);
    assert_eq!(stats["summary"]["totalTokens"], 6);
    assert_eq!(stats["modelUsage"][0]["requestCount"], 1);
    let usage = ops.client_usage(&key).unwrap();
    assert_eq!(usage["summary"]["inputTokens"], 4);
    assert_eq!(usage["summary"]["outputTokens"], 2);
    let reads = ops
        .statistics(StatsQuery {
            kind: Some("response_access".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(reads["summary"]["total"], 3);
    assert!(
        reads["records"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["modelOutcome"].is_null() && r["inputTokens"].is_null())
    );
    assert_eq!(ops.snapshot()["active"], 0);
}

#[tokio::test]
async fn background_terminal_updates_only_the_original_once_without_cooling_on_historical_errors() {
    for (initial, terminal) in [("queued", "completed"), ("in_progress", "failed")] {
        let f = Fixture::new("http-sse").await;
        let ops = &f.state.operations;
        let respond =
            |v: Value| *f.upstream.response_override.lock().unwrap() = Some(v.to_string());
        respond(json!({"id":"resp_job","object":"response","status":initial,"output":[]}));
        let (status, v) = f
            .json(
                "/v1/responses",
                json!({"model":"test-model","input":"queued","background":true}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{v}");
        let stats = || {
            ops.statistics(StatsQuery {
                kind: Some("inference".into()),
                ..Default::default()
            })
            .unwrap()
        };
        let before = stats();
        assert_eq!(before["records"][0]["modelOutcome"], initial);
        assert_eq!(before["summary"]["inferenceSucceeded"], 0);
        assert_eq!(before["summary"]["inferenceFailed"], 0);
        respond(
            json!({"id":"wrong_id","status":"completed","usage":{"input_tokens":6,"output_tokens":2,"total_tokens":8}}),
        );
        read_saved(&f, "GET", "resp_job").await;
        assert_eq!(stats()["records"][0]["modelOutcome"], initial);
        let mut result = json!({"id":"resp_job","object":"response","status":terminal,"usage":{"input_tokens":4,"output_tokens":2,"output_tokens_details":{"reasoning_tokens":1},"total_tokens":6}});
        if terminal == "failed" {
            result["error"] = json!({"code":"rate_limit_exceeded"});
        }
        if terminal == "completed" {
            respond(json!({"id":"resp_job","status":"completed"}));
            read_saved(&f, "GET", "resp_job").await;
            let no_usage = stats();
            assert_eq!(no_usage["summary"]["inferenceSucceeded"], 1);
            assert!(no_usage["summary"]["totalTokens"].is_null());
            respond(
                json!({"id":"resp_job","status":"failed","error":{"code":"rate_limit_exceeded"}}),
            );
            read_saved(&f, "GET", "resp_job").await;
            assert_eq!(stats()["records"][0]["modelOutcome"], "completed");
        }
        respond(result);
        tokio::join!(
            read_saved(&f, "GET", "resp_job"),
            read_saved(&f, "GET", "resp_job")
        );
        respond(
            json!({"id":"resp_job","status":"completed","usage":{"input_tokens":9,"output_tokens":2,"total_tokens":11}}),
        );
        read_saved(&f, "GET", "resp_job").await;
        let after = stats();
        assert_eq!(after["summary"]["total"], 1);
        assert_eq!(after["summary"]["totalTokens"], 6);
        assert_eq!(after["summary"]["reasoningOutputTokens"], 1);
        assert_eq!(after["records"][0]["reasoningOutputTokens"], 1);
        assert_eq!(after["records"][0]["modelOutcome"], terminal);
        assert_eq!(after["records"][0]["id"], before["records"][0]["id"]);
        assert_eq!(
            after["summary"]["inferenceSucceeded"],
            u32::from(terminal == "completed")
        );
        assert_eq!(
            ops.snapshot()["accounts"][0]["health"]["state"],
            "available"
        );
    }
}

#[tokio::test]
async fn http_rate_limit_on_lookup_is_current_and_cools_the_account() {
    let f = Fixture::new("http-sse").await;
    let (status, v) = f
        .json(
            "/v1/responses",
            json!({"model":"test-model","input":"hello","store":true}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    f.upstream.limit_lookups.store(true, Ordering::SeqCst);
    let response = f
        .request(
            "GET",
            &format!("/v1/responses/{}", v["id"].as_str().unwrap()),
            Body::empty(),
            "application/json",
        )
        .await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    to_bytes(response.into_body(), 4096).await.unwrap();
    let ops = &f.state.operations;
    let stats = ops
        .statistics(StatsQuery {
            kind: Some("response_access".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(stats["records"][0]["errorCode"], "UPSTREAM_RATE_LIMITED");
    assert_eq!(stats["summary"]["inferenceRequests"], 0);
    assert_eq!(ops.snapshot()["accounts"][0]["health"]["state"], "cooling");
}

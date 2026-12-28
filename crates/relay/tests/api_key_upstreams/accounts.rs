use super::*;

#[tokio::test]
async fn clear_key_preserves_upstream_settings_without_contacting_the_provider() {
    let f = Fixture::new("ws-first").await;
    let before = f.upstream.calls.lock().unwrap().len();
    let path = format!("/api/accounts/{}", f.account);
    let rev = f.revision();
    let (status, _) = f
        .admin(&format!("{path}/logout"), json!({"revision":rev}))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(f.revision(), rev);
    let response = f
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("{path}/credentials"))
                .header("host", "127.0.0.1:4317")
                .header("content-type", "application/json")
                .body(Body::from(json!({"revision":rev}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["remote"],
        "notRequested"
    );
    let account = serde_json::to_value(&f.state.profiles.list().await[0]).unwrap();
    assert!(account["credentialSource"].is_null());
    assert_eq!(
        account["upstream"],
        json!({"baseUrl":f.base,"transport":"ws-first","hasApiKey":false})
    );
    assert!(f.state.operations.snapshot()["accounts"][0]["route"].is_null());
    let (status, _) = f
        .admin(
            &format!("{path}/activation"),
            json!({"revision":f.revision(),"enabled":true}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(f.upstream.calls.lock().unwrap().len(), before);
    let (status, result) = f.admin(&format!("{path}/upstream"), json!({"revision":f.revision(),"baseUrl":f.base,"apiKey":"replacement","transport":"ws-first"})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(result["hasApiKey"], true);
    f.activate().await;
    assert_eq!(
        f.upstream.calls.lock().unwrap().last().unwrap().1,
        "Bearer replacement"
    );
}

#[tokio::test]
async fn direct_upstream_routes_and_models_work_through_a_secondary_group() {
    let mut f = Fixture::new("http-sse").await;
    let (status, group) = f
        .admin(
            "/api/groups",
            json!({"revision":f.revision(),"name":"secondary","enabled":true}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _) = f.admin(&format!("/api/accounts/{}/policy", f.account), json!({"revision":f.revision(),"groupIds":[DEFAULT_GROUP,group["id"]],"enabled":true,"maxConcurrency":2})).await;
    assert_eq!(status, StatusCode::OK);
    f.key = f
        .state
        .operations
        .create_api_key(
            serde_json::from_value::<ApiKeyCreate>(
                json!({"name":"secondary caller","groupIds":[group["id"]]}),
            )
            .unwrap(),
        )
        .unwrap()
        .secret;
    let (status, _) = f
        .admin(
            &format!("/api/groups/{DEFAULT_GROUP}"),
            json!({"revision":f.revision(),"name":"default","enabled":false}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let models = f
        .request("GET", "/v1/models", Body::empty(), "application/json")
        .await;
    assert_eq!(models.status(), StatusCode::OK);
    let models: Value =
        serde_json::from_slice(&to_bytes(models.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(models["data"][0]["id"], "test-model");
    let (status, body) = f
        .json(
            "/v1/responses",
            json!({"model":"test-model","input":"hello","tools":[{"type":"vendor_tool"}]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let query =
        serde_json::from_value::<StatsQuery>(json!({"groupId":group["id"],"kind":"inference"}))
            .unwrap();
    assert_eq!(
        f.state.operations.statistics(query).unwrap()["summary"]["succeeded"],
        1
    );
}

#[tokio::test]
async fn imports_are_disabled_and_http_preserves_parameters_errors_and_identity() {
    let f = Fixture::new("http-sse").await;
    let payload = json!({"model":"test-model","input":[
        {"role":"developer","content":[{"type":"input_text","text":"stable fixture",
            "prompt_cache_breakpoint":{"mode":"explicit"}}]},
        {"role":"user","content":"hello"}],
        "prompt_cache_options":{"mode":"explicit","ttl":"30m"},"prompt_cache_key":"synthetic-cache-key",
        "store":true,"temperature":0.7,"vendor_extension":{"nested":123},"tools":[{"type":"vendor_tool"}]});
    let (status, response) = f.json("/v1/responses", payload.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response["upstream_extension"]["kept"], true);
    {
        let calls = f.upstream.calls.lock().unwrap();
        let mut expected = payload;
        expected["reasoning"]["effort"] = json!("low");
        assert_eq!(
            serde_json::from_slice::<Value>(&calls.last().unwrap().2).unwrap(),
            expected
        );
        assert!(
            calls
                .iter()
                .all(|(_, auth, _)| auth == "Bearer upstream-test-secret")
        );
    }
    let view = serde_json::to_value(f.state.profiles.list().await).unwrap();
    assert!(!view.to_string().contains("upstream-test-secret"));
    assert!(view[0]["pid"].is_null());
    assert_eq!(view[0]["upstream"]["hasApiKey"], true);
    let models = f
        .request("GET", "/v1/models", Body::empty(), "application/json")
        .await;
    let models: Value =
        serde_json::from_slice(&to_bytes(models.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(models["data"][0]["id"], "test-model");
    for code in [401, 429, 500] {
        // Each status is the first outcome on its own upstream identity.
        let f = Fixture::new("http-sse").await;
        let r = f
            .request(
                "POST",
                "/v1/responses",
                json!({"model":format!("error-{code}"),"input":"x"}).to_string(),
                "application/json",
            )
            .await;
        assert_eq!(r.status().as_u16(), code);
        assert_eq!(r.headers()["retry-after"], "7");
        let v: Value =
            serde_json::from_slice(&to_bytes(r.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(v["error"]["code"], "upstream_exact");
        if code == 429 || code == 401 {
            let count = f.upstream.calls.lock().unwrap().len();
            let health = &f.state.operations.snapshot()["accounts"][0]["health"];
            assert_eq!(health["state"], "cooling");
            let delay = health["retryAt"].as_u64().unwrap() - codex_relay::now_ms();
            if code == 429 {
                assert!((5000..=7000).contains(&delay));
            }
            f.state.operations.set_queue(f.revision(), 64, 1).unwrap();
            let (status, body) = f
                .json("/v1/responses", json!({"model":"test-model","input":"x"}))
                .await;
            assert_eq!(status.as_u16(), if code == 429 { 429 } else { 503 });
            assert_eq!(
                body["error"]["code"],
                if code == 429 {
                    "ACCOUNT_COOLDOWN"
                } else {
                    "ACCOUNT_ISOLATED"
                }
            );
            assert_eq!(f.upstream.calls.lock().unwrap().len(), count);
        }
    }
}

#[tokio::test]
async fn credential_update_is_private_revisioned_and_invalidates_previous_response() {
    let f = Fixture::new("http-sse").await;
    let (_, v) = f
        .json("/v1/responses", json!({"model":"test-model","input":"x"}))
        .await;
    let id = v["id"].as_str().unwrap();
    let update = json!({"revision":f.revision(),"baseUrl":f.base,"transport":"http-sse","apiKey":"rotated-secret"});
    let (s, v) = f
        .admin(
            &format!("/api/accounts/{}/upstream", f.account),
            update.clone(),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v.get("apiKey").is_none());
    let (s, _) = f
        .admin(&format!("/api/accounts/{}/upstream", f.account), update)
        .await;
    assert_eq!(s, StatusCode::CONFLICT);
    let (s, _) = f
        .json(
            "/v1/responses",
            json!({"model":"test-model","input":"next","previous_response_id":id}),
        )
        .await;
    assert!(!s.is_success());
    let (s, _) = f
        .json("/v1/responses", json!({"model":"test-model","input":"new"}))
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        f.upstream.calls.lock().unwrap().last().unwrap().1,
        "Bearer rotated-secret"
    );
}

#[tokio::test]
async fn base_url_validation_rejects_loops_and_credentials_without_creating_accounts() {
    let f = Fixture::new("http-sse").await;
    for base in [
        "http://127.0.0.1:4317/v1",
        "https://user:password@example.test/v1",
        "https://example.test/v1?api_key=x",
        "file:///tmp/key",
    ] {
        let(s,_)=f.admin("/api/accounts",json!({"name":"invalid","source":"api-key","upstream":{"baseUrl":base,"apiKey":"secret"}})).await;
        assert!(!s.is_success());
    }
    assert_eq!(f.state.profiles.list().await.len(), 1);
    let (s, _) = f
        .admin(
            &format!("/api/accounts/{}/upstream", f.account),
            json!({"revision":f.revision(),"baseUrl":f.base,"apiKey":""}),
        )
        .await;
    assert!(!s.is_success());
    let (s, _) = f
        .admin(&format!("/api/accounts/{}/start", f.account), json!({}))
        .await;
    assert!(!s.is_success());
}

#[tokio::test]
async fn model_discovery_is_optional_and_readiness_uses_routes() {
    let f = Fixture::new("http-sse").await;
    let (s, _) = f
        .admin(
            &format!("/api/accounts/{}/activation", f.account),
            json!({"revision":f.revision(),"enabled":false}),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let(s,v)=f.admin("/api/accounts",json!({"name":"no model list","source":"api-key","upstream":{"baseUrl":format!("{}/no-models",f.base),"apiKey":"upstream-test-secret"}})).await;
    assert_eq!(s, StatusCode::CREATED);
    let (s, v) = f
        .admin(
            &format!("/api/accounts/{}/activation", v["id"].as_str().unwrap()),
            json!({"revision":f.revision(),"enabled":true}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(f.state.operations.has_inference_routes());
    assert!(f.state.operations.inference_models(None).is_empty());
    let (s, v) = f
        .json(
            "/v1/responses",
            json!({"model":"custom-unlisted-model","input":"hello"}),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert!(v["id"].is_string());
    assert!(
        f.upstream
            .calls
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .0
            .contains("/no-models/responses")
    );
}

#[tokio::test]
async fn mixed_group_admits_once_and_native_sessions_exclude_direct_accounts() {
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
    assert_eq!(
        f.state
            .operations
            .native_inference_route(DEFAULT_GROUP, "test-model")
            .unwrap()
            .0,
        native.id
    );
    for tool in [
        json!({"type":"mcp","server_url":"https://example.invalid/mcp","server_label":"fixture","require_approval":"always"}),
        json!({"type":"tool_search","execution":"server"}),
        json!({"type":"shell","environment":{"type":"container_auto"}}),
    ] {
        let body = json!({"model":"test-model","input":"fixture","tools":[{"type":"function","name":"echo"},tool]});
        let (status, result) = f.json("/v1/responses", body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{result}");
        let calls = f.upstream.calls.lock().unwrap();
        let data: Value = serde_json::from_slice(&calls.last().unwrap().2).unwrap();
        assert_eq!(data["tools"], body["tools"]);
    }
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
    let (s, v) = f
        .json(
            "/v1/responses",
            json!({"model":"test-model","input":"hello","vendor_parameter":true}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(f.state.operations.snapshot()["active"], 1);
    let id = f.account.parse().unwrap();
    let busy = f
        .state
        .operations
        .begin(Some(id), None, "diagnostic", "test reservation", true)
        .unwrap();
    let (s, _) = f
        .admin(
            &format!("/api/accounts/{}/upstream", f.account),
            json!({"revision":f.revision(),"baseUrl":f.base,"apiKey":"new-secret"}),
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT);
    drop(busy);
    drop(occupied);
    assert_eq!(f.state.operations.snapshot()["active"], 0);
}

#[tokio::test]
async fn saving_unchanged_upstream_preserves_bindings_connections_and_revision_even_while_busy() {
    for transport in ["http-sse", "ws-first"] {
        let f = Fixture::new(transport).await;
        let (status, compacted) = f
            .json(
                "/v1/responses/compact",
                json!({"model":"test-model","input":[]}),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        let (status, first) = f
            .json(
                "/v1/responses",
                json!({"model":"test-model","input":compacted["output"]}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let revision = f.revision();
        let route = f.state.operations.snapshot()["accounts"][0]["route"].clone();
        let busy = f
            .state
            .operations
            .begin(
                Some(f.account.parse().unwrap()),
                None,
                "diagnostic",
                "fixture",
                true,
            )
            .unwrap();
        let (status, value) = f.admin(&format!("/api/accounts/{}/upstream",f.account),json!({"revision":revision,"baseUrl":format!(" {}/ ",f.base),"transport":transport})).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(f.revision(), revision);
        assert_eq!(f.state.operations.snapshot()["accounts"][0]["route"], route);
        drop(busy);
        let (status, continued) = f
            .json(
                "/v1/responses",
                json!({"model":"test-model","previous_response_id":first["id"],"input":"next"}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{continued}");
        if transport == "ws-first" {
            assert_eq!(f.upstream.sockets.load(Ordering::SeqCst), 1);
        }
        let (status, continued) = f
            .json(
                "/v1/responses",
                json!({"model":"test-model","input":compacted["output"]}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{continued}");
    }
}

#[tokio::test]
async fn api_key_backup_restores_configuration_and_secret_without_manual_key_entry() {
    let mut f = Fixture::new("ws-first").await;
    let (status, backup) = f
        .admin("/api/accounts/export", json!({"accountIds":[f.account]}))
        .await;
    assert_eq!(status, StatusCode::OK, "{backup}");
    let item = &backup["items"][0];
    assert_eq!(
        item["upstream"],
        json!({"baseUrl":f.base,"apiKey":"upstream-test-secret","transport":"ws-first"})
    );
    assert!(item["document"].is_null());
    assert_eq!(item["requiresReconnect"], false);
    let (status, deleted) = f
        .admin(
            "/api/accounts/batch",
            json!({"revision":f.revision(),"action":"delete","accountIds":[f.account]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    let calls = f.upstream.calls.lock().unwrap().len();
    let (status, restored) = f.admin("/api/accounts/batch",json!({"revision":f.revision(),"action":"import","items":[{"note":"","autoName":false,"name":item["name"],"source":"api-key","groupIds":item["groupIds"],"maxConcurrency":item["maxConcurrency"],"upstream":item["upstream"]}]})).await;
    assert_eq!(status, StatusCode::OK, "{restored}");
    assert_eq!(restored["status"], "completed");
    assert!(!restored.to_string().contains("upstream-test-secret"));
    assert_eq!(f.upstream.calls.lock().unwrap().len(), calls);
    f.account = restored["items"][0]["accountId"].as_str().unwrap().into();
    let view = f.state.profiles.list().await;
    let account = serde_json::to_value(
        view.iter()
            .find(|a| a.profile.id.to_string() == f.account)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(account["upstream"]["hasApiKey"], true);
    assert_eq!(account["upstream"]["baseUrl"], f.base);
    assert_eq!(account["upstream"]["transport"], "ws-first");
    assert!(!account.to_string().contains("upstream-test-secret"));
    assert_eq!(
        f.state.operations.snapshot()["accounts"][0]["enabled"],
        false
    );
    f.activate().await;
    let (status, response) = f
        .json(
            "/v1/responses",
            json!({"model":"test-model","input":"restored","background":true}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(
        f.upstream.calls.lock().unwrap().last().unwrap().1,
        "Bearer upstream-test-secret"
    );
}

#[tokio::test]
async fn ordered_key_uses_fallback_then_keeps_response_on_its_original_group() {
    let mut f = Fixture::new("http-sse").await;
    let (status, primary) = f
        .admin(
            "/api/groups",
            json!({"revision":f.revision(),"name":"primary","enabled":true}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, created) = f
        .admin(
            "/api/api-keys",
            json!({"name":"priority","groupIds":[primary["id"],DEFAULT_GROUP]}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    f.key = created["secret"].as_str().unwrap().into();
    let (status, first) = f
        .json(
            "/v1/responses",
            json!({"model":"test-model","input":"hello"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let (status,_)=f.admin(&format!("/api/accounts/{}/policy", f.account),json!({"revision":f.revision(),"groupIds":[DEFAULT_GROUP,primary["id"]],"enabled":true,"maxConcurrency":2})).await;
    assert_eq!(status, StatusCode::OK);
    let (status, follow) = f
        .json(
            "/v1/responses",
            json!({"model":"test-model","input":"follow","previous_response_id":first["id"]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{follow}");
    let (status, new) = f
        .json("/v1/responses", json!({"model":"test-model","input":"new"}))
        .await;
    assert_eq!(status, StatusCode::OK, "{new}");
    for (group, count) in [(json!(DEFAULT_GROUP), 2), (primary["id"].clone(), 1)] {
        let query =
            serde_json::from_value::<StatsQuery>(json!({"groupId":group,"kind":"inference"}))
                .unwrap();
        assert_eq!(
            f.state.operations.statistics(query).unwrap()["summary"]["succeeded"],
            count
        );
    }
}

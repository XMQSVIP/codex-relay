//! Real management-router responses exported for the console's typed contracts.
//! Uses isolated storage and synthetic data; no native process or model request.
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use codex_relay::{
    admin::{AdminState, ModelCatalog, router},
    error::Error,
    operations::{DEFAULT_GROUP, quota::normalize_reading},
    provider::Provider,
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

async fn call(app: &axum::Router, path: &str, body: Option<Value>) -> Value {
    call_method(app, if body.is_some() { "POST" } else { "GET" }, path, body).await
}

async fn call_method(app: &axum::Router, method: &str, path: &str, body: Option<Value>) -> Value {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("host", "127.0.0.1:4317")
                .header("origin", "http://127.0.0.1:4317")
                .header("content-type", "application/json")
                .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 5 * 1024 * 1024)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        status == StatusCode::OK || status == StatusCode::CREATED,
        "{path}: {body}"
    );
    body
}

#[tokio::test]
async fn management_responses_cover_console_contract_variants() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("accounts");
    // A missing executable must still produce a repairable row in the actual API.
    let broken = temp.path().join("native-codex/versions/0.170.0");
    std::fs::create_dir_all(&broken).unwrap();
    std::fs::write(
        broken.join("relay-release.json"),
        serde_json::to_vec(&json!({
            "version":"0.170.0", "installedAt":1, "sha256":"0".repeat(64), "integrity":"fixture",
            "executable": if cfg!(windows) { "bin/codex.exe" } else { "bin/codex" }
        }))
        .unwrap(),
    )
    .unwrap();
    let state = AdminState::new_with_network(4317, root.clone(), None, vec![])
        .await
        .unwrap();
    let app = router(state.clone(), temp.path().join("web"));
    let transport_default = call(&app, "/api/settings/transport", None).await;
    let access_default = call(&app, "/api/settings/access", None).await;
    let access_changed = call(
        &app,
        "/api/settings/access",
        Some(json!({
            "passwordEnabled":false,"allowPublicAccess":true,
            "userAgentAllowlist":{"regex":true,"rules":["^Codex/","^SDK/"]}
        })),
    )
    .await;
    assert_eq!(
        access_changed["userAgentAllowlist"]["rules"],
        json!(["^Codex/", "^SDK/"])
    );
    let affinity_default = call(&app, "/api/operations", None).await;
    assert_eq!(affinity_default["nativeAffinityTtlHours"], 24);
    assert_eq!(affinity_default["nativeAffinityWaitSeconds"], 5);
    let affinity_changed = call(
        &app,
        "/api/settings/native-affinity",
        Some(json!({
            "revision": affinity_default["revision"], "nativeAffinityTtlHours": 30, "nativeAffinityWaitSeconds": 0
        })),
    )
    .await;
    assert_eq!(affinity_changed["nativeAffinityTtlHours"], 30);
    assert_eq!(affinity_changed["nativeAffinityWaitSeconds"], 0);
    assert_eq!(affinity_default["modelMappings"], json!([]));
    assert_eq!(affinity_default["requestBodyLimitMiB"], 128);
    let adaptive = call(
        &app,
        "/api/settings/request-body-limit",
        Some(json!({"revision":affinity_changed["revision"],"requestBodyLimitMiB":0})),
    )
    .await;
    assert_eq!(adaptive["requestBodyLimitMiB"], 0);
    let custom = call(
        &app,
        "/api/settings/request-body-limit",
        Some(json!({"revision":adaptive["revision"],"requestBodyLimitMiB":192})),
    )
    .await;
    assert_eq!(custom["requestBodyLimitMiB"], 192);
    let mappings = json!([{"source":"client-alias","target":"contract-model"}]);
    let mapped = call(
        &app,
        "/api/settings/model-mappings",
        Some(json!({"revision":custom["revision"],"modelMappings":mappings})),
    )
    .await;
    assert_eq!(mapped["modelMappings"], mappings);
    assert_eq!(mapped["modelTrace"]["schedule"]["enabled"], true);
    assert_eq!(mapped["modelTrace"]["schedule"]["intervalHours"], 24);
    assert_eq!(mapped["modelTrace"]["schedule"]["reasoningEffort"], "low");
    assert_eq!(mapped["modelTrace"]["autoUpdate"], true);
    assert_eq!(mapped["modelTrace"]["skipDegraded"], false);
    assert_eq!(mapped["modelTrace"]["builtin"], true);
    assert!(mapped["modelTrace"]["checkedAt"].is_null());
    let schedule =
        json!({"enabled":false,"intervalHours":12,"model":"gpt-5.4","reasoningEffort":"xhigh"});
    let changed = call(
        &app,
        "/api/settings/model-trace",
        Some(json!({"revision":mapped["revision"],"schedule":schedule,"autoUpdate":false})),
    )
    .await;
    assert_eq!(changed["modelTrace"]["schedule"], schedule);
    assert_eq!(changed["modelTrace"]["autoUpdate"], false);
    let connection_saved = call(
        &app,
        "/api/settings/connection",
        Some(json!({
            "revision":changed["revision"],"globalLimitAuto":false,"globalLimit":8,
            "queueLimit":123,"queueTimeoutSeconds":45,"retentionDays":21,
            "nativeAffinityTtlHours":36,"nativeAffinityWaitSeconds":4,
            "requestBodyLimitMiB":256,"modelMappings":[],"schedule":schedule,"autoUpdate":true,
            "skipDegraded":false
        })),
    )
    .await;
    assert_eq!(
        connection_saved["revision"],
        changed["revision"].as_u64().unwrap() + 1
    );
    assert_eq!(connection_saved["manualGlobalLimit"], 8);
    assert_eq!(connection_saved["queueLimit"], 123);
    assert_eq!(connection_saved["nativeAffinityWaitSeconds"], 4);
    assert_eq!(connection_saved["retentionDays"], 21);
    assert_eq!(connection_saved["modelTrace"]["autoUpdate"], true);
    assert_eq!(connection_saved["modelTrace"]["skipDegraded"], false);
    assert_eq!(connection_saved["modelTrace"]["schedule"], schedule);
    assert_eq!(connection_saved["modelMappings"], json!([]));
    assert_eq!(connection_saved["requestBodyLimitMiB"], 256);
    let connection = call(&app, "/api/overview?view=connection", None).await;
    assert_eq!(connection["operations"], connection_saved);
    let isolated = call(
        &app,
        "/api/accounts",
        Some(json!({"name":"Contract isolated", "note":"Contract note", "autoName":true})),
    )
    .await;
    let labels = call(
        &app,
        &format!(
            "/api/accounts/{}/metadata",
            isolated["id"].as_str().unwrap()
        ),
        Some(json!({"metadataRevision":isolated["metadataRevision"],"note":"Saved contract note"})),
    )
    .await;
    assert_eq!(labels["note"], "Saved contract note");
    call(
        &app,
        "/api/accounts",
        Some(json!({"name":"Contract native","nativeConfig":true})),
    )
    .await;
    call(&app, "/api/accounts", Some(json!({
        "name":"Contract API", "source":"api-key",
        "upstream":{"baseUrl":"http://127.0.0.1:9/v1","apiKey":"synthetic-contract-only","transport":"http-sse"}
    }))).await;
    call(&app,"/api/settings/access",Some(json!({"passwordEnabled":false,"allowPublicAccess":false,"userAgentAllowlist":{"regex":false,"rules":[]}}))).await;
    let siwc = call(
        &app,
        "/api/accounts",
        Some(json!({"source":"siwc","name":"SIWC contract"})),
    )
    .await;
    assert_eq!(siwc["source"], "siwc");
    let id: Uuid = isolated["id"].as_str().unwrap().parse().unwrap();
    let provider = Provider {
        execution: Default::default(),
        id: "contract-provider".into(),
        model: "contract-model".into(),
        base_url: "http://127.0.0.1:9/v1".into(),
        auth: "chatgpt".into(),
        forward_headers: vec![],
        required_headers: vec![],
        mcp_servers: vec![],
    };
    let revision = state.operations.snapshot()["revision"].as_u64().unwrap();
    state
        .operations
        .set_inference_route(id, revision, Some(provider.clone()))
        .unwrap();
    let path = format!("/api/accounts/{id}/quota");
    // Exercise production discovery before checking real management serialization.
    let (client, server) = tokio::io::duplex(8192);
    let (r, w) = tokio::io::split(client);
    let rpc = codex_relay::rpc::Rpc::from_io(r, w);
    let discovery = tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (r, mut w) = tokio::io::split(server);
        let mut lines = BufReader::new(r).lines();
        for method in ["model/list", "modelProvider/capabilities/read"] {
            let request: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(request["method"], method);
            let result = if method == "model/list" {
                json!({"data":[{"model":"contract-model","inputModalities":["text","image","audio"],"supportedReasoningEfforts":[{"reasoningEffort":"high","description":"High"}],"serviceTiers":[{"id":"ultrafast","name":"Ultrafast","description":"Synthetic tier"}],"defaultServiceTier":"ultrafast"},{"model":"unknown-metadata"}],"nextCursor":null})
            } else {
                json!({"webSearch":true,"imageGeneration":false})
            };
            w.write_all(format!("{}\n", json!({"id":request["id"],"result":result})).as_bytes())
                .await
                .unwrap();
        }
    });
    let capabilities =
        codex_relay::operations::runtime::discover(&rpc, &provider, "synthetic-install").await;
    assert!(!capabilities.stale);
    assert_eq!(capabilities.models[0]["inputModalities"][2], "audio");
    assert_eq!(capabilities.models[0]["serviceTiers"][0]["id"], "ultrafast");
    assert_eq!(capabilities.models[0]["defaultServiceTier"], "ultrafast");
    assert!(capabilities.models[1]["serviceTiers"].is_null());
    discovery.await.unwrap();
    state
        .operations
        .publish_capabilities(id, capabilities)
        .unwrap();
    let mut quotas = vec![json!({"name":"unknown","value":call(&app, &path, None).await})];
    for (name, code) in [
        ("unsupported", "QUOTA_UNSUPPORTED"),
        ("error-before-reading", "SYNTHETIC_QUOTA_ERROR"),
    ] {
        state
            .operations
            .publish_quota_reading(
                id,
                &provider,
                "contract-identity".into(),
                Err(Error::new(code, "Synthetic contract result")),
            )
            .unwrap();
        quotas.push(json!({"name":name,"value":call(&app, &path, None).await}));
    }
    for (name, used) in [("supported", 25), ("blocked", 100)] {
        let mut reading = normalize_reading(
            &json!({"rateLimits":{
                "limitId":"codex",
                "primary":{"usedPercent":used,"windowDurationMins":300,"resetsAt":codex_relay::now_ms()/1000+3600},
                "secondary":{"usedPercent":null,"windowDurationMins":10080,"resetsAt":null},
                "credits":{"balance":"10.5","hasCredits":used < 100,"unlimited":false},
                "rateLimitReachedType":if used == 100 {Some("usage_limit_reached")} else {None}
            }}),
            true,
        ).unwrap();
        reading.reset_credits = Some(serde_json::from_value(json!({
            "availableCount":1,"checkedAt":codex_relay::now_ms(),
            "credits":[{"id":"synthetic-reset","resetType":"manual","status":"available","expiresAt":null}]
        })).unwrap());
        state
            .operations
            .publish_quota_reading(id, &provider, "contract-identity".into(), Ok(reading))
            .unwrap();
        quotas.push(json!({"name":name,"value":call(&app, &path, None).await}));
    }
    for (name, status) in [
        ("retry-with-stale-reading", "supported"),
        ("error-with-stale-reading", "error"),
    ] {
        state
            .operations
            .publish_quota_reading(
                id,
                &provider,
                "contract-identity".into(),
                Err(Error::new("QUOTA_TIMEOUT", "Synthetic timeout")),
            )
            .unwrap();
        let value = call(&app, &path, None).await;
        assert_eq!(value["status"], status);
        assert_eq!(value["stale"], true);
        assert_eq!(value["blocked"], true);
        assert_eq!(value["errorCode"].is_null(), status == "supported");
        quotas.push(json!({"name":name,"value":value}));
    }

    let now = codex_relay::now_ms() as i64;
    let stats_path = format!("/api/statistics?from={}&to={}", now - 60_000, now + 60_000);
    let empty = call(&app, &stats_path, None).await;
    let db = Connection::open(root.join("operations/operations.sqlite3")).unwrap();
    for (input, output, status, actual_tier) in [
        (None, None, "failed", None),
        (Some(0_i64), Some(0_i64), "succeeded", Some("default")),
        (Some(100), Some(20), "succeeded", Some("priority")),
    ] {
        db.execute(
            "INSERT INTO requests(id,started_at,finished_at,kind,action,account_id,account_name,group_id,
             group_name,key_id,key_name,status,model,input_tokens,output_tokens,cached_input_tokens,wait_ms,duration_ms,service_tier,response_service_tier)
             VALUES(?1,?2,?3,'inference','responses',?4,'Contract isolated',?5,'Default',?6,'Contract key',?7,
             'contract-model',?8,?9,?10,0,10,'priority',?11)",
            params![Uuid::new_v4().to_string(), now - 100, now - 90, id.to_string(), DEFAULT_GROUP.to_string(),
                "30000000-0000-0000-0000-000000000001", status, input, output, input.map(|_| 0), actual_tier],
        ).unwrap();
    }
    db.execute(
        "UPDATE requests SET reasoning_effort='low',reasoning_output_tokens=8,first_delta_ms=200,first_response_ms=250,wait_ms=50,scheduling=?1 WHERE input_tokens=100",
        [json!({"originalModel":"client-alias","originalReasoningEffort":"none","nativeExecution":{
            "thread":"rebuilt","reason":"history_shortened_after_compaction","autoCompaction":false,
            "compactionUnfinished":true,
            "rebuild":{"historyItems":24,"injectedItems":23,"hasAudio":true,"hasImages":false}
        }}).to_string()],
    )
    .unwrap();
    db.execute(
        "UPDATE requests SET action='responses.compact',upstream_transport='http',scheduling=?1 WHERE input_tokens=0",
        [json!({"directReason":"API Key 账户使用上游直连","compactionTrigger":"auto"}).to_string()],
    )
    .unwrap();
    let metrics = call(
        &app,
        &format!(
            "/api/accounts/metrics?from={}&to={}&accountId={id}",
            now - 60_000,
            now + 60_000
        ),
        None,
    )
    .await;
    assert!(!metrics["models"].as_array().unwrap().is_empty());
    assert!(metrics["recent24h"]["successRate"].is_number());
    let populated = call(&app, &stats_path, None).await;
    let summary_only = call(&app, &format!("{stats_path}&summaryOnly=true"), None).await;
    assert_eq!(summary_only["records"], json!([]));
    for field in ["summary", "trend", "keyUsage", "accountUsage", "modelUsage"] {
        assert_eq!(summary_only[field], populated[field]);
    }
    let page = call(
        &app,
        &format!("{stats_path}&recordsOnly=true&page=99"),
        None,
    )
    .await;
    assert_eq!(page["records"], populated["records"]);
    assert_eq!(
        page["summary"],
        json!({"total":populated["summary"]["total"]})
    );
    assert_eq!(page["page"], 1);
    for field in ["trend", "keyUsage", "accountUsage", "modelUsage"] {
        assert!(page.get(field).is_none());
    }
    assert_eq!(empty["records"].as_array().unwrap().len(), 0);
    assert_eq!(populated["records"].as_array().unwrap().len(), 3);
    assert_eq!(populated["summary"]["inputTokens"], 100);
    assert_eq!(populated["summary"]["averageFirstResponseMs"], 250.0);
    assert_eq!(populated["summary"]["averageModelFirstResponseMs"], 200.0);
    assert_eq!(
        populated["keyUsage"][0]["averageModelFirstResponseMs"],
        200.0
    );
    let bucket = populated["trend"]
        .as_array()
        .unwrap()
        .iter()
        .find(|bucket| bucket["inferenceRequests"] == 3)
        .unwrap();
    for item in [
        bucket,
        &populated["summary"],
        &populated["keyUsage"][0],
        &populated["modelUsage"][0],
        &populated["accountUsage"][0],
        &metrics["accounts"][0],
        &metrics["models"][0],
    ] {
        assert_eq!(item["reasoningOutputTokens"], 8);
        assert_eq!(item["reasoningKnownRequests"], 1);
        assert_eq!(item["totalTokens"], 120);
    }
    assert_eq!(bucket["cacheKnownRequests"], 2);
    assert_eq!(bucket["cacheKnownInputTokens"], 100);
    assert_eq!(bucket["cachedInputTokens"], 0);
    assert_eq!(bucket["cacheHitRate"], 0.0);
    let overview = call(&app, "/api/overview", None).await;
    assert_eq!(overview["accounts"].as_array().unwrap().len(), 4);
    let created = call(
        &app,
        "/api/api-keys",
        Some(json!({"name":"console-fixture","groupIds":[DEFAULT_GROUP]})),
    )
    .await;
    let edited_key = call(&app,
        &format!("/api/api-keys/{}", created["key"]["id"].as_str().unwrap()),
        Some(json!({"revision":created["key"]["revision"],"models":["contract-model","client-alias","client-alias"],"deniedModels":["blocked"]})),
    ).await;
    assert_eq!(edited_key["id"], created["key"]["id"]);
    assert_eq!(
        edited_key["models"],
        json!(["client-alias", "contract-model"])
    );
    assert!(edited_key.get("secret").is_none());
    let keys = call(&app, "/api/api-keys", None).await;
    let guide = call(&app, "/api/api-keys?connectionOnly=true", None).await;
    assert!(
        keys["keys"]
            .as_array()
            .is_some_and(|items| !items.is_empty())
    );
    assert_eq!(guide["keys"], json!([]));
    for field in [
        "baseUrl",
        "localBaseUrl",
        "networkEndpoints",
        "inferenceEnabled",
    ] {
        assert_eq!(guide[field], keys[field]);
    }
    let mut console_views = Vec::new();
    for view in [
        "accounts",
        "groups",
        "keys",
        "guide",
        "history",
        "queue",
        "connection",
        "security",
        "diagnostics",
    ] {
        let data = call(&app, &format!("/api/overview?view={view}"), None).await;
        assert_eq!(data["view"], view);
        assert_eq!(data["version"], overview["version"]);
        assert_eq!(data["accountCount"], 4);
        for key in [
            "draining",
            "storageHealthy",
            "revision",
            "queued",
            "hasEnabledDegradedAccount",
        ] {
            assert_eq!(data["operations"][key], overview["operations"][key]);
        }
        if view == "accounts" {
            assert_eq!(data["accounts"], overview["accounts"]);
            let selected = call(
                &app,
                &format!("/api/overview?view=accounts&accountId={id}"),
                None,
            )
            .await;
            assert_eq!(selected["accountCount"], 4);
            assert_eq!(selected["accounts"].as_array().unwrap().len(), 1);
            assert_eq!(selected["accounts"][0]["id"], id.to_string());
            assert_eq!(
                selected["operations"]["accounts"].as_array().unwrap().len(),
                1
            );
            assert_eq!(selected["operations"]["accounts"][0]["id"], id.to_string());
            let health = &selected["operations"]["accounts"][0]["health"];
            assert_eq!(health.get("recoveryConcurrency"), Some(&Value::Null));
            assert_eq!(health["rateLimitFailures"], 0);
            // Window usage ends at each read's timestamp.
            let policies = |snapshot: &Value| {
                let mut policies = snapshot["operations"]["accounts"]
                    .as_array()
                    .unwrap()
                    .clone();
                for policy in &mut policies {
                    if let Some(windows) = policy["quota"]["windows"].as_array_mut() {
                        for window in windows {
                            if let Some(usage) = window["usage"].as_object_mut() {
                                usage.remove("to");
                            }
                        }
                    }
                }
                policies
            };
            assert_eq!(policies(&data), policies(&overview));
        } else {
            assert!(data.get("accounts").is_none());
        }
        if view == "history" {
            let bindings = &data["operations"]["responseBindings"];
            assert_eq!(bindings["historyCount"], 0);
            assert_eq!(bindings["sessionCount"], 0);
            for kind in ["itemId", "reference", "encrypted"] {
                assert_eq!(bindings["lookups"][kind], json!({"checked":0,"matched":0}));
            }
            assert_eq!(
                data["operations"]["responseBindings"],
                overview["operations"]["responseBindings"]
            );
        }
        console_views.push(data);
    }
    assert!(
        overview["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|account| account["state"] == "ready")
    );
    let claims = json!({"exp":4102444800u64,"sub":"contract-user","https://api.openai.com/auth":{"chatgpt_account_id":"contract-workspace","chatgpt_user_id":"contract-user"}});
    let credential = json!({"access_token":format!("e30.{}.signature",URL_SAFE_NO_PAD.encode(claims.to_string()))});
    call(
        &app,
        &format!("/api/accounts/{id}/credentials"),
        Some(json!({"document":credential})),
    )
    .await;
    let ids: Vec<_> = overview["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|account| account["source"] != "siwc")
        .map(|account| account["id"].clone())
        .collect();
    let group = call(
        &app,
        "/api/groups",
        Some(json!({
            "revision":state.operations.snapshot()["revision"],"name":"team","enabled":true,"models":["contract-model"],"deniedModels":["blocked"]
        })),
    )
    .await;
    let group_id = group["id"].as_str().unwrap();
    let changed = call(
        &app,
        &format!("/api/groups/{group_id}/members"),
        Some(json!({
            "revision":state.operations.snapshot()["revision"],"add":ids,"remove":[]
        })),
    )
    .await;
    assert_eq!(
        state.operations.snapshot()["groups"][1]["memberCount"],
        ids.len()
    );
    let team_key = call(
        &app,
        "/api/api-keys",
        Some(json!({"name":"team key","groupIds":[DEFAULT_GROUP,group_id]})),
    )
    .await;
    let paused = call(
        &app,
        &format!("/api/api-keys/{}", team_key["key"]["id"].as_str().unwrap()),
        Some(json!({"revision":1,"state":"paused"})),
    )
    .await;
    let copied = call(
        &app,
        &format!(
            "/api/groups/{group_id}/keys/{}/copy",
            paused["id"].as_str().unwrap()
        ),
        Some(json!({"revision":paused["revision"]})),
    )
    .await;
    assert_eq!(copied["secret"], team_key["secret"]);
    let credential = copied["secret"].as_str().unwrap();
    assert_eq!(credential.len(), 46);
    assert_eq!(
        paused["prefix"],
        format!("{}…{}", &credential[..11], &credential[42..])
    );
    let group_keys = call(&app, &format!("/api/groups/{group_id}/keys"), None).await;
    assert_eq!(group_keys["keys"], json!([paused]));
    assert!(group_keys["keys"][0].get("secret").is_none());
    let backup = call(
        &app,
        "/api/accounts/export",
        Some(json!({"accountIds":ids})),
    )
    .await;
    let exported = backup["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["document"].is_object())
        .unwrap();
    let imported = call(&app, "/api/accounts/batch", Some(json!({
        "revision":state.operations.snapshot()["revision"],"action":"import",
        "items":[{"note":"","autoName":false,"name":"Duplicate contract account","source":"isolated","document":exported["document"],"groupIds":[DEFAULT_GROUP],"maxConcurrency":3}]
    }))).await;
    assert_eq!(imported["items"][0]["code"], "DUPLICATE_ACCOUNT");
    let clear = call_method(
        &app,
        "DELETE",
        &format!("/api/accounts/{id}/credentials"),
        Some(json!({"revision":state.operations.snapshot()["revision"]})),
    )
    .await;
    assert_eq!(clear["remote"], "notRequested");
    // Refuse discovery at a local proxy. The relay must report the partial
    // result without keeping the session or exposing a credential.
    let siwc_id = siwc["id"].as_str().unwrap();
    let path = root.join(siwc_id).join("siwc.json");
    let registration = json!({"client_id":"contract-app","subject":"test","host":"test","session":{
        "access_token":"synthetic-at","refresh_token":"synthetic-rt","scope":"test",
        "expires":0,"refreshing":false,"generation":Uuid::new_v4()
    }});
    codex_relay::oauth::save(&path, &registration)
        .await
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = format!("http://{}", listener.local_addr().unwrap());
    state
        .operations
        .set_account_proxy(
            siwc_id.parse().unwrap(),
            state.operations.snapshot()["revision"].as_u64().unwrap(),
            serde_json::from_value(json!({"mode":"custom","url":proxy})).unwrap(),
        )
        .unwrap();
    let reject = tokio::spawn(async move {
        drop(listener.accept().await.unwrap());
    });
    let logout = call(
        &app,
        &format!("/api/accounts/{siwc_id}/logout"),
        Some(json!({"revision":state.operations.snapshot()["revision"]})),
    )
    .await;
    tokio::time::timeout(std::time::Duration::from_secs(3), reject)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(logout["remote"], "siwcUnconfirmed");
    let saved = codex_relay::oauth::load(&path).await.unwrap();
    assert!(saved["session"].is_null());
    assert_eq!(saved["client_id"], "contract-app");
    assert!(!logout.to_string().contains("synthetic"));
    let logs = call(&app, "/api/settings/service-log", None).await;
    assert_eq!(logs["level"], "INFO");
    let mut update = json!({"revision":0,"settings":{"level":"DEBUG","fileMiB":5,"backups":1,"retentionDays":3}});
    let verbose = call(&app, "/api/settings/service-log", Some(update.clone())).await;
    assert_eq!(verbose["level"], "DEBUG");
    assert!(verbose["debugUntil"].is_number());
    update["revision"] = json!(1);
    update["settings"]["level"] = json!("INFO");
    let normal = call(&app, "/api/settings/service-log", Some(update)).await;
    assert!(normal["debugUntil"].is_null());
    let debug_off = call(&app, "/api/settings/debug", None).await;
    let debug_on = call(
        &app,
        "/api/settings/debug",
        Some(json!({"enabled":true,"revision":debug_off["revision"]})),
    )
    .await;
    let raw_id = populated["records"][0]["id"].as_str().unwrap();
    db.execute("UPDATE requests SET request_content=?1,response_content=?2 WHERE id=?3", params![
        json!({"body":"{ \"input\": \"contract prompt\" }","debug":true,"encoding":"utf8","textOmitted":false,"truncated":false,"complete":true}).to_string(),
        json!({"body":"data: [DONE]\n\n","debug":true,"encoding":"utf8","transport":"sse","statusCode":200,"truncated":false,"complete":true}).to_string(), raw_id
    ]).unwrap();
    let raw_content = call(&app, &format!("/api/requests/{raw_id}/content"), None).await;
    let debug_disabled = call(
        &app,
        "/api/settings/debug",
        Some(json!({"enabled":false,"revision":debug_on["revision"]})),
    )
    .await;
    let content_id = populated["records"][0]["id"].as_str().unwrap();
    let debug_content = call(&app, &format!("/api/requests/{content_id}/content"), None).await;
    let installations = ["automatic", "standalone"].map(|mode| {
            let installation: codex_relay::installation::Installation = serde_json::from_value(json!({
                "format":1,"preparedAt":0,"manuallyConfigured":mode != "automatic",
                "desktopExecutable":(mode != "standalone").then(|| temp.path().join("Codex.exe")),
                "appServerExecutable":temp.path().join("codex.exe"),
                "archive":(mode != "standalone").then(|| temp.path().join("app.asar")),"appServerSha256":"fixture",
                "appServerVersion":"codex-cli 0.177.1","sourceFiles":[],
                "nativeClientInfo":{"name":"codex_desktop","title":"Codex Desktop",
                    "version":if mode=="automatic" {"26.1209.22210"} else {"0.177.1"}}
            })).unwrap();
            json!({"name":mode,"value":installation})
        });
    let model_catalog = ModelCatalog::try_from(json!({
        "identity": "private-cache-tag",
        "models": [{"slug":"test-model","display_name":"Test","base_instructions":"Test",
            "context_window":123456,"tool_mode":"code_mode_only",
            "supported_reasoning_levels":[{"effort":"high","description":"High"}]}]
    }))
    .unwrap();
    assert_eq!(overview["managedCodex"]["platform"], std::env::consts::OS);
    assert_eq!(overview["managedCodex"]["autoUpgrade"], false);
    if overview["managedCodex"]["supported"] == true {
        assert_eq!(overview["managedCodex"]["versions"][0]["needsRepair"], true);
    }
    assert_eq!(
        overview["managedCodex"]["supported"],
        cfg!(all(
            any(target_os = "linux", target_os = "macos", windows),
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))
    );
    let current = state.operations.snapshot();
    let order: Vec<_> = current["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .filter(|a| a["id"] != codex_relay::operations::DESKTOP_ACCOUNT.to_string())
        .map(|a| a["id"].clone())
        .collect();
    let order_saved = call(
        &app,
        "/api/accounts/order",
        Some(json!({"revision":current["revision"],"accountIds":order})),
    )
    .await;
    assert_eq!(order_saved["accountOrder"], json!(order));
    let corpus = json!({
        "orderSaved":order_saved,
        "modelCatalog": model_catalog,
        "accountMetrics":metrics,
        "consoleViews":console_views,
        "connectionOnly":guide,
        "connectionSaved":connection_saved,
        "accessSettings":[{"name":"default","value":access_default},{"name":"allowlist","value":access_changed}],
        "editedKey":edited_key,
        "copiedGroupKey":copied,
        "groupKeys":group_keys,
        "groupMembersUpdated":changed,
        "overviewInstallation": overview["installation"],
        "installationError": overview.get("installationError").expect("installation check result"),
        "installationCheckedAt": overview.get("installationCheckedAt").expect("last installation check"),
        "runtimeClient": codex_relay::profiles::RuntimeClient {
            pid: 42,
            app_server_version: Some("codex-cli 0.179.0-alpha.5.1".into()),
            app_server_sha256: "runtime-fixture".into(),
            client_info: codex_relay::installation::NativeClientInfo {
                name: "codex_desktop".into(), title: "Codex Desktop".into(), version: "26.1215.22330".into()
            },
            user_agent: None
        },
        "managedCodex": overview["managedCodex"],
        "installations": installations,
        "transportSettings":[{"name":"default","value":transport_default}],
        "serviceLogs":[{"name":"default","value":logs},{"name":"debug","value":verbose},{"name":"normal","value":normal}],
        "debugSettings":[{"name":"off","value":debug_off},{"name":"on","value":debug_on},{"name":"disabled","value":debug_disabled}],
        "requestContents":[{"name":"raw","value":raw_content},{"name":"cleared","value":debug_content}],
        "operations":state.operations.snapshot(),
        "affinitySettings": [{"name":"default","value":affinity_default},{"name":"changed","value":affinity_changed}],
        "accountBackup":backup,
        "accountImport":imported,
        "accountExits":[{"name":"clear","value":clear},{"name":"siwc","value":logout}],
        "accounts": overview["accounts"],
        "quotas": quotas,
        "requestPage":page,
        "statistics": [{"name":"empty","value":empty},{"name":"populated","value":populated}],
    });
    if let Some(output) = std::env::var_os("BRIDGE_ADMIN_CONTRACT_OUTPUT") {
        std::fs::write(output, serde_json::to_vec_pretty(&corpus).unwrap()).unwrap();
    }
}

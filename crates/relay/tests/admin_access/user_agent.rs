use super::*;

async fn save_agents(app: &Router, regex: bool, rules: Value) -> (StatusCode, Value) {
    let (status, body, _) = call(
        app,
        "POST",
        "/api/settings/access",
        json!({
            "passwordEnabled":false, "allowPublicAccess":true,
            "userAgentAllowlist":{"regex":regex,"rules":rules}
        }),
        None,
        LOCAL,
        false,
    )
    .await;
    (status, body)
}

async fn client_request(
    app: &Router,
    key: &str,
    method: &str,
    path: &str,
    agents: &[&str],
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("host", LOCAL)
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json");
    for agent in agents {
        builder = builder.header("user-agent", *agent);
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::from("{}")).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 65536).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

#[tokio::test]
async fn client_ua_allowlist_applies_only_to_model_calls_and_survives_restart() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("accounts");
    let state = AdminState::new_with_network(4317, root.clone(), None, vec![])
        .await
        .unwrap();
    let app = router(state.clone(), temp.path().join("web"));
    let client = client_router(
        state.clone(),
        AccessPolicy::new(&[format!("http://{LOCAL}/v1")], &[]).unwrap(),
    );
    let key = state
        .operations
        .create_api_key(
            serde_json::from_value(json!({
                "name":"ua test", "groupIds":[DEFAULT_GROUP]
            }))
            .unwrap(),
        )
        .unwrap()
        .secret;
    let responses = "/v1/responses";
    // {} reaches model validation only when the UA check succeeds.
    assert_eq!(
        client_request(&app, &key, "POST", responses, &[]).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        save_agents(&app, false, json!(["SDK.1"])).await.0,
        StatusCode::OK
    );
    assert_eq!(
        client_request(&app, &key, "POST", responses, &["SDK.1"])
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        client_request(&app, &key, "POST", responses, &["SDKx1"])
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let rules = json!([r"^Codex/\d+\.", r"(?i)^my-client$", "allowed-suffix$"]);
    assert_eq!(
        save_agents(&app, true, rules.clone()).await.0,
        StatusCode::OK
    );
    for router in [&app, &client] {
        for (method, path) in [
            ("POST", responses),
            ("GET", responses),
            ("GET", "/v1/native"),
            ("POST", "/v1/responses/compact"),
            ("POST", "/v1/images/generations"),
            ("POST", "/v1/images/edits"),
            ("POST", "/v1/alpha/search"),
        ] {
            let (status, body) = client_request(router, &key, method, path, &["not-allowed"]).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {body}");
            assert_eq!(body["error"]["code"], "USER_AGENT_REJECTED");
            assert!(!body.to_string().contains("Codex"));
        }
        assert_eq!(
            client_request(router, "invalid", "POST", responses, &[])
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
        for agents in [
            vec![],
            vec!["  "],
            vec!["Codex/2.0", "other"],
            vec!["prefix-Codex/2.0"],
        ] {
            assert_eq!(
                client_request(router, &key, "POST", responses, &agents)
                    .await
                    .0,
                StatusCode::FORBIDDEN
            );
        }
        for agent in [
            "Codex/2.0",
            "MY-CLIENT",
            &format!("{}allowed-suffix", "x".repeat(600)),
        ] {
            assert_eq!(
                client_request(router, &key, "POST", responses, &[agent])
                    .await
                    .0,
                StatusCode::BAD_REQUEST
            );
        }
        for path in ["/v1/models", "/v1/usage"] {
            assert_eq!(
                client_request(router, &key, "GET", path, &[]).await.0,
                StatusCode::OK
            );
        }
        for method in ["GET", "DELETE"] {
            assert_ne!(
                client_request(router, &key, method, "/v1/responses/resp_missing", &[])
                    .await
                    .0,
                StatusCode::FORBIDDEN
            );
        }
    }
    assert_eq!(state.operations.snapshot()["active"], 0);
    assert_eq!(state.operations.snapshot()["queued"], 0);
    assert_eq!(
        state.operations.statistics(Default::default()).unwrap()["summary"]["total"],
        0
    );
    for invalid in [
        json!(["ok", "["]),
        json!([" "]),
        json!(["x".repeat(513)]),
        json!(vec!["x"; 33]),
    ] {
        let (status, error) = save_agents(&app, true, invalid).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
        assert_eq!(error["error"]["code"], "INVALID_INPUT");
    }
    let (status, updated, _) = call(
        &app,
        "POST",
        "/api/settings/access",
        json!({
            "passwordEnabled":false, "allowPublicAccess":true
        }),
        None,
        LOCAL,
        false,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["userAgentAllowlist"]["rules"], rules);
    assert!(
        call(&app, "GET", "/api/session", Value::Null, None, LOCAL, false)
            .await
            .1
            .get("userAgentAllowlist")
            .is_none()
    );
    drop(client);
    drop(app);
    drop(state);
    let state = AdminState::new_with_network(4317, root, None, vec![])
        .await
        .unwrap();
    let app = router(state, temp.path().join("web"));
    assert_eq!(
        client_request(&app, &key, "POST", responses, &[]).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        client_request(&app, &key, "POST", responses, &["Codex/1.0"])
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(save_agents(&app, false, json!([])).await.0, StatusCode::OK);
    assert_eq!(
        client_request(&app, &key, "POST", responses, &[]).await.0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn changing_ua_rules_gates_new_work_on_open_model_sockets() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{
        connect_async,
        tungstenite::{Message, client::IntoClientRequest},
    };
    let temp = tempfile::tempdir().unwrap();
    let state = AdminState::new_with_network(4317, temp.path().join("accounts"), None, vec![])
        .await
        .unwrap();
    let app = router(state.clone(), temp.path().join("web"));
    let key = state
        .operations
        .create_api_key(
            serde_json::from_value(json!({
                "name":"ua socket test","groupIds":[DEFAULT_GROUP]
            }))
            .unwrap(),
        )
        .unwrap()
        .secret;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let client = client_router(
        state.clone(),
        AccessPolicy::new(&[format!("http://{address}/v1")], &[]).unwrap(),
    );
    let server = tokio::spawn(async move { axum::serve(listener, client).await.unwrap() });
    for path in ["responses", "native"] {
        let mut request = format!("ws://{address}/v1/{path}")
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("authorization", format!("Bearer {key}").parse().unwrap());
        request
            .headers_mut()
            .insert("user-agent", "SDK/1.0".parse().unwrap());
        assert_eq!(
            save_agents(&app, false, json!(["SDK/1.0"])).await.0,
            StatusCode::OK
        );
        let (mut socket, _) = connect_async(request.clone()).await.unwrap();
        assert_eq!(
            save_agents(&app, true, json!(["^Other/"])).await.0,
            StatusCode::OK
        );
        assert!(
            matches!(connect_async(request).await, Err(tokio_tungstenite::tungstenite::Error::Http(resp)) if resp.status() == StatusCode::FORBIDDEN)
        );
        let frame = if path == "responses" {
            json!({"type":"response.create","model":"m","input":"test","generate":false})
        } else {
            json!({"id":1,"method":"thread/start","params":{"model":"m"}})
        };
        socket
            .send(Message::Text(frame.to_string().into()))
            .await
            .unwrap();
        let response = tokio::time::timeout(std::time::Duration::from_secs(3), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let event: Value = serde_json::from_str(response.to_text().unwrap()).unwrap();
        if path == "responses" {
            assert_eq!(event["status"], 403);
            assert_eq!(event["error"]["code"], "USER_AGENT_REJECTED");
        } else {
            assert_eq!(event["params"]["code"], "USER_AGENT_REJECTED");
        }
        socket.close(None).await.unwrap();
    }
    assert_eq!(state.operations.snapshot()["active"], 0);
    server.abort();
}

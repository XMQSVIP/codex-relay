use super::*;

#[tokio::test]
async fn public_access_is_independent_of_password_and_gates_both_routers_immediately() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("accounts");
    let state = AdminState::new_with_network(4317, root.clone(), None, vec![])
        .await
        .unwrap();
    let web = temp.path().join("web");
    tokio::fs::create_dir(&web).await.unwrap();
    tokio::fs::write(web.join("index.html"), "test console")
        .await
        .unwrap();
    let app = router(state.clone(), web.clone());
    let client = client_router(
        state.clone(),
        AccessPolicy::new(&[format!("http://{PUBLIC}/v1")], &[]).unwrap(),
    );
    assert_eq!(
        call(
            &app,
            "GET",
            "/api/settings/access",
            Value::Null,
            None,
            LOCAL,
            false
        )
        .await
        .1,
        json!({"passwordEnabled":false,"allowPublicAccess":true,"userAgentAllowlist":{"regex":false,"rules":[]}})
    );
    assert_eq!(
        call(
            &app,
            "GET",
            "/api/operations",
            Value::Null,
            None,
            PUBLIC,
            true
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        call(
            &client,
            "GET",
            "/v1/models",
            Value::Null,
            None,
            PUBLIC,
            true
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/settings/access",
            json!({"passwordEnabled":false,"allowPublicAccess":false}),
            None,
            LOCAL,
            false,
        )
        .await
        .0,
        StatusCode::OK
    );
    for path in [
        "/",
        "/healthz",
        "/api/session",
        "/api/operations",
        "/api/session/login",
        "/v1/models",
        "/v1/native",
    ] {
        for host in [LOCAL, PUBLIC] {
            let result = call(
                &app,
                if path.ends_with("login") {
                    "POST"
                } else {
                    "GET"
                },
                path,
                json!({"password":""}),
                None,
                host,
                true,
            )
            .await;
            assert_eq!(result.0, StatusCode::FORBIDDEN, "{path} {host}");
            assert_eq!(result.1["error"]["code"], "PUBLIC_ACCESS_DISABLED");
        }
    }
    assert_eq!(
        call(
            &client,
            "GET",
            "/v1/models",
            Value::Null,
            None,
            PUBLIC,
            true
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    // A loopback reverse proxy preserving a public Host also cannot bypass the switch.
    assert_eq!(
        call(
            &app,
            "GET",
            "/api/operations",
            Value::Null,
            None,
            PUBLIC,
            false
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let enabled = call(
        &app,
        "POST",
        "/api/settings/access",
        json!({"passwordEnabled":false,"allowPublicAccess":true}),
        None,
        LOCAL,
        false,
    )
    .await;
    assert_eq!(enabled.0, StatusCode::OK);
    assert_eq!(
        enabled.1,
        json!({"passwordEnabled":false,"allowPublicAccess":true,"userAgentAllowlist":{"regex":false,"rules":[]}})
    );
    for path in ["/", "/healthz", "/api/session", "/api/operations"] {
        assert_eq!(
            call(&app, "GET", path, Value::Null, None, PUBLIC, true)
                .await
                .0,
            StatusCode::OK,
            "{path}"
        );
    }
    for app in [&app, &client] {
        assert_eq!(
            call(app, "GET", "/v1/models", Value::Null, None, PUBLIC, true)
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
    }
    let key = state
        .operations
        .create_api_key(
            serde_json::from_value::<ApiKeyCreate>(
                json!({"name":"public test","groupIds":[DEFAULT_GROUP]}),
            )
            .unwrap(),
        )
        .unwrap();
    for app in [&app, &client] {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/models")
                    .header("host", PUBLIC)
                    .header("authorization", format!("Bearer {}", key.secret))
                    .extension(ConnectInfo(
                        "203.0.113.4:45678".parse::<SocketAddr>().unwrap(),
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }
    for origin in [
        "https://evil.example",
        "null",
        "https://bridge.example.com:1234",
    ] {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/session")
                    .header("host", PUBLIC)
                    .header("origin", origin)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }
    let same = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/session")
                .header("host", PUBLIC)
                .header("origin", format!("http://{PUBLIC}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(same.status(), StatusCode::OK);
    // Preserve an explicitly supplied default port when comparing HTTPS Origin.
    for (host, origin, expected) in [
        (
            "bridge.example.com:80",
            "http://bridge.example.com",
            StatusCode::OK,
        ),
        (
            "bridge.example.com:80",
            "https://bridge.example.com",
            StatusCode::FORBIDDEN,
        ),
        (
            "bridge.example.com:443",
            "https://bridge.example.com",
            StatusCode::OK,
        ),
        (
            "bridge.example.com:443",
            "http://bridge.example.com",
            StatusCode::FORBIDDEN,
        ),
    ] {
        let result = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/session")
                    .header("host", host)
                    .header("origin", origin)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(result.status(), expected, "{host} {origin}");
    }
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/settings/access",
            json!({"passwordEnabled":false,"allowPublicAccess":false}),
            None,
            PUBLIC,
            true
        )
        .await
        .0,
        StatusCode::OK
    );
    for app in [&app, &client] {
        assert_eq!(
            call(app, "GET", "/v1/models", Value::Null, None, PUBLIC, true)
                .await
                .0,
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(
        call(
            &app,
            "GET",
            "/api/operations",
            Value::Null,
            None,
            LOCAL,
            false
        )
        .await
        .0,
        StatusCode::OK
    );
    drop(client);
    drop(app);
    drop(state);
    let reopened = AdminState::new_with_network(4317, root, None, vec![])
        .await
        .unwrap();
    assert_eq!(
        call(
            &router(reopened, web),
            "GET",
            "/api/settings/access",
            Value::Null,
            None,
            LOCAL,
            false
        )
        .await
        .1,
        json!({"passwordEnabled":false,"allowPublicAccess":false,"userAgentAllowlist":{"regex":false,"rules":[]}})
    );
}

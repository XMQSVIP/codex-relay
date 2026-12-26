use super::*;
use crate::{backend::Backend, installation, responses};
use axum::{Json, Router, routing::post};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[tokio::test]
#[ignore = "Requires BRIDGE_NATIVE_INSTALLATION; isolated native app-server with mock Responses only"]
async fn siwc_native_wire() {
    let install: installation::Installation = serde_json::from_slice(
        &std::fs::read(std::env::var("BRIDGE_NATIVE_INSTALLATION").unwrap()).unwrap(),
    )
    .unwrap();
    installation::validate(&install).await.unwrap();
    let directory = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let access = Access {
        test_url: Some(format!("http://{address}/v1")),
        bearer: "SYNTHETIC_SIWC_TOKEN".into(),
        auth: "siwc:test".into(),
        generation: Uuid::new_v4(),
    };
    let (tx, mut rx) = mpsc::channel(8);
    let app=Router::new().route("/v1/models",axum::routing::get(|headers:axum::http::HeaderMap| async move {
        assert_eq!(headers["authorization"],"Bearer SYNTHETIC_SIWC_TOKEN");
        Json(json!({"models":[{"slug":"gpt-6.1-sol","visibility":"list"}]}))
    })).route("/v1/responses",post(move |headers:axum::http::HeaderMap,Json(body):Json<Value>|async move{
        tx.send((headers,body)).await.unwrap();
        let item=json!({"type":"message","id":"msg_test","role":"assistant","status":"completed","content":[{"type":"output_text","text":"OK","annotations":[]}]});
        let events=[json!({"type":"response.output_item.done","output_index":0,"item":item}),json!({"type":"response.completed","response":{"id":"resp_test","status":"completed","output":[item],"usage":{"input_tokens":2000,"input_tokens_details":{"cached_tokens":1024},"output_tokens":5,"total_tokens":2005}}})];
        ([("content-type","text/event-stream")],events.iter().map(|v|format!("data: {v}\n\n")).collect::<String>())
    }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let proxy = serde_json::from_value(json!({"mode":"direct","url":""})).unwrap();
    let model = "gpt-6.1-sol";
    let backend = Backend::start_siwc(&install, directory.path(), &proxy, &access, Some(model))
        .await
        .unwrap();
    let provider = backend.siwc_provider.as_ref().unwrap();
    let mut caps =
        crate::operations::runtime::discover(&backend.rpc, provider, &install.app_server_sha256)
            .await;
    filter_models(&mut caps, &backend).unwrap();
    assert!(!caps.stale, "{:?}", caps.error_code);
    for effort in ["low", "high"] {
        let request=responses::Request::parse(json!({"model":model,"store":false,"input":"reply OK","reasoning":{"effort":effort},"tools":[],"tool_choice":"none"})).unwrap();
        let (out, mut stream) = mpsc::channel(128);
        let reader = tokio::spawn(async move { while stream.recv().await.is_some() {} });
        let summary = tokio::time::timeout(
            Duration::from_secs(35),
            responses::run(
                &backend.rpc,
                provider,
                directory.path(),
                &request,
                &request.input,
                out,
                CancellationToken::new(),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        reader.await.unwrap();
        assert_eq!(summary.outcome, "completed", "{:?}", summary.error_code);
        assert_eq!(summary.usage.unwrap().cached_input_tokens, Some(1024));
        let (headers, body) = rx.try_recv().unwrap();
        assert_eq!(headers["authorization"], "Bearer SYNTHETIC_SIWC_TOKEN");
        assert_eq!(headers["originator"], NAME);
        assert_eq!(body["stream"], true);
        assert_eq!(body["store"], false);
        assert_eq!(body["model"], model);
        assert_eq!(body["reasoning"]["effort"], effort);
        assert!(body["input"].is_array());
        for field in [
            "previous_response_id",
            "conversation",
            "metadata",
            "prompt_cache_retention",
            "temperature",
            "max_output_tokens",
            "top_p",
            "multi_agent",
            "background",
            "user",
        ] {
            assert!(body.get(field).is_none(), "unsupported field {field}");
        }
        assert!(
            !body["tools"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|t| matches!(
                    t["type"].as_str(),
                    Some("tool_search" | "image_generation" | "programmatic_tool_calling")
                ))
        );
        assert!(rx.try_recv().is_err());
    }
    backend.stop().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn public_access_and_extra_listeners_block_authorization() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = Profiles::open(dir.path().join("profiles")).await.unwrap();
    let id = p.create_with_source("client", "siwc").await.unwrap().id;
    let admin = crate::admin_access::Access::open(dir.path().join("admin.json"))
        .await
        .unwrap();
    p.configure_siwc(admin, false);
    assert!(p.login(id, "siwc").await.is_err());
    assert!(p.login_status(id, None).await.unwrap().is_null());
    p.siwc.admin = None;
    p.siwc.listeners = true;
    assert!(p.login(id, "siwc").await.is_err());
    assert!(!p.siwc_path(id).exists());
}

const SCOPE: &str = "openid email profile offline_access resource.invoke chatgpt.tokens.use.direct";
fn registration(host: String) -> Registration {
    Registration {
        client_id: "oaiapp_test".into(),
        subject: "verified-subject".into(),
        email: None,
        host,
        session: Some(Session {
            access_token: "synthetic_access".into(),
            refresh_token: "synthetic_refresh".into(),
            scope: SCOPE.into(),
            expires: crate::now_ms() / 1000 + 3600,
            refreshing: false,
            generation: Uuid::new_v4(),
        }),
    }
}
#[tokio::test]
async fn callback_correlates_and_failed_reauth_preserves_the_previous_registration() {
    let temp = tempfile::tempdir().unwrap();
    let profiles = Profiles::open(temp.path().into()).await.unwrap();
    let id = profiles
        .create_with_source("siwc", "siwc")
        .await
        .unwrap()
        .id;
    let native = profiles.create("native").await.unwrap().id;
    assert!(profiles.login(native, "siwc").await.is_err());
    assert!(profiles.login(id, "chatgpt").await.is_err());
    assert!(profiles.import_credentials(id, json!({})).await.is_err());
    let start = profiles.login(id, "siwc").await.unwrap();
    let params = |view: &Value| {
        url::Url::parse(view["authUrl"].as_str().unwrap())
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect::<std::collections::HashMap<_, _>>()
    };
    let q = params(&start);
    assert_eq!(q["client_id"], DYNAMIC);
    assert_eq!(q["resource"], RESOURCE);
    assert_eq!(q["agent_name_hint"], NAME);
    assert_eq!(q["code_challenge_method"], "S256");
    assert!(q["ext_agent_host_id"].starts_with("urn:uuid:"));
    assert!(!q.contains_key("code_verifier"));
    profiles
        .cancel_login(id, start["loginId"].as_str().unwrap())
        .await
        .unwrap();
    let path = profiles.siwc_path(id);
    let saved = serde_json::to_value(registration(q["ext_agent_host_id"].clone())).unwrap();
    oauth::save(&path, &saved).await.unwrap();
    let view = profiles.login(id, "siwc").await.unwrap();
    let next = params(&view);
    assert_eq!(next["ext_agent_host_id"], q["ext_agent_host_id"]);
    assert_eq!(next["client_id"], "oaiapp_test");
    assert!(!next.contains_key("agent_name_hint"));
    for key in ["nonce", "state", "code_challenge"] {
        assert_ne!(next[key], q[key]);
    }
    assert!(!view.to_string().contains("synthetic_"));
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    let callback = &next["redirect_uri"];
    assert_eq!(
        client
            .get(callback)
            .query(&[("state", "wrong"), ("error", "access_denied")])
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        profiles.login_status(id, None).await.unwrap()["status"],
        "waiting"
    );
    assert_eq!(
        client
            .get(callback)
            .query(&[
                ("state", next["state"].as_str()),
                ("error", "access_denied")
            ])
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let s = profiles.login_status(id, None).await.unwrap();
            if s["status"] == "failed" {
                assert!(s.get("authUrl").is_none());
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(oauth::load(&path).await.unwrap(), saved);
    assert!(!profiles.home(id).join("auth.json").exists());
    assert!(profiles.export_credentials(id).await.unwrap().is_none());
    assert_eq!(
        profiles.credential_source(id).await.unwrap().as_deref(),
        Some("siwc")
    );
    assert!(
        !serde_json::to_string(&profiles.list().await)
            .unwrap()
            .contains("synthetic_")
    );
    let access = profiles.siwc_access(id).await.unwrap();
    assert!(access.provider("m").is_siwc());
    assert!(!access.provider("m").is_chatgpt_account());
    assert!(
        !serde_json::to_string(&access.provider("m"))
            .unwrap()
            .contains("synthetic_")
    );
    let mut command = tokio::process::Command::new("unused");
    access.configure(&mut command);
    assert!(
        command
            .as_std()
            .get_args()
            .all(|a| !a.to_string_lossy().contains("synthetic_"))
    );
    assert_eq!(
        command
            .as_std()
            .get_envs()
            .find(|(k, _)| *k == "ACCESS_TOKEN")
            .unwrap()
            .1
            .unwrap(),
        "synthetic_access"
    );
}

#[tokio::test]
async fn refresh_rotates_atomically_and_uncertain_results_are_not_replayed() {
    let temp = tempfile::tempdir().unwrap();
    let profiles = Profiles::open(temp.path().into()).await.unwrap();
    let id = profiles
        .create_with_source("siwc", "siwc")
        .await
        .unwrap()
        .id;
    let path = profiles.siwc_path(id);
    let mut record = registration(profiles.siwc_host().await.unwrap());
    oauth::save(&path, &serde_json::to_value(&record).unwrap())
        .await
        .unwrap();
    let before = profiles.siwc_access(id).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
    let router=Router::new().route("/token",post(|axum::Form(form):axum::Form<std::collections::HashMap<String,String>>|async move{
        assert_eq!(form["client_id"],"oaiapp_test");assert_eq!(form["refresh_token"],"synthetic_refresh");assert_eq!(form["resource"],RESOURCE);assert!(!form.contains_key("scope"));
        Json(json!({"access_token":"new_access","refresh_token":"new_refresh","expires_in":3600,"token_type":"Bearer"}))
    }));
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    record.refresh(&path, &http, &endpoint).await.unwrap();
    let after = profiles.siwc_access(id).await.unwrap();
    assert_eq!(after.bearer, "new_access");
    assert_eq!(before.auth, after.auth);
    assert_ne!(
        Access::key(Some(&before), [0; 32]).unwrap(),
        Access::key(Some(&after), [0; 32]).unwrap()
    );
    assert_eq!(
        load(&path)
            .await
            .unwrap()
            .unwrap()
            .session
            .unwrap()
            .refresh_token,
        "new_refresh"
    );
    assert!(
        record
            .refresh(&path, &http, &format!("{endpoint}/invalid"))
            .await
            .is_err()
    );
    assert!(profiles.siwc_access(id).await.is_err());
    assert!(
        load(&path)
            .await
            .unwrap()
            .unwrap()
            .session
            .unwrap()
            .refreshing
    );
    server.abort();
}
#[test]
fn scope_and_catalog_are_not_entitlements_from_the_bundled_cli() {
    assert!(tokens::check_scope(SCOPE).is_ok());
    for scope in [
        "openid email profile",
        "offline_access resource.invoke chatgpt.tokens.use.direct.extra",
        "offline_access chatgpt.tokens.use.direct",
    ] {
        assert!(tokens::check_scope(scope).is_err());
    }
    let available=catalog(&json!({"models":[{"slug":"m","visibility":"list"},{"slug":"hidden","visibility":"hidden"},{"slug":"bad model","visibility":"list"}]})).unwrap();
    assert_eq!(available, ["m"]);
    let mut bundled = json!({"models":[{"slug":"hidden"},{"slug":"m"}]});
    assert!(select(&available, Some("hidden"), &mut bundled).is_err());
    assert_eq!(select(&available, None, &mut bundled).unwrap(), "m");
    assert_eq!(bundled["models"], json!([{"slug":"m"}]));
}

mod compact;

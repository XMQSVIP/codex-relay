//! All routes below are loopback only. An isolated account starts out with no
//! credential, no model catalog, no installation and no native process.
use super::*;
use axum::{
    Json, Router,
    body::Bytes,
    http::HeaderMap,
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
pub(super) const NATIVE_UA: &str =
    "Codex Desktop/1.2.3-alpha.4 (fixture; arm64) unknown (Codex Desktop; 5.6.7)";
pub(super) static PREDICTIONS: AtomicUsize = AtomicUsize::new(0);
static RENEW: AtomicUsize = AtomicUsize::new(0);
static LOST: AtomicUsize = AtomicUsize::new(0);
fn expired() -> String {
    let data = json!({"exp":crate::now_ms()/1000-60,"sub":"local","https://api.openai.com/auth":{"chatgpt_account_id":"other"}});
    format!("e30.{}.signature", URL_SAFE_NO_PAD.encode(data.to_string()))
}
pub(super) fn routes() -> Router {
    Router::new()
    .route("/models",get(|h:HeaderMap,uri:axum::http::Uri|async move {
        assert!(h.contains_key("authorization"));
        assert_eq!(uri.query(),Some(concat!("client_version=",env!("BRIDGE_OFFICIAL_BUILD_VERSION"))));
        Json(json!({"models":[{"slug":"test-model","visibility":"list","priority":1,"input_modalities":["audio","image","text"],"service_tiers":[{"id":"ultrafast"}],"supported_reasoning_levels":[{"effort":"custom_effort"}]}]}))
    }))
    .route("/wham/predictions/config",get(|h:HeaderMap,uri:axum::http::Uri|async move {
        assert_eq!(h["chatgpt-account-id"],"test-account");
        assert!(h["authorization"].to_str().unwrap().starts_with("Bearer e30."));
        assert!(uri.query().is_none());
        assert!(!h.contains_key("thread-id"));
        if PREDICTIONS.fetch_add(1,Ordering::SeqCst) == 0 {
            assert_eq!(h[USER_AGENT],NATIVE_UA);
            assert_eq!(h["originator"],"Codex Desktop");
        }
        Json(json!({"is_enabled":true,"prompt":"synthetic next message","prompt_version":"fixture-v1","prediction_model":"","prediction_reasoning_effort":"high","unsupported_models":[super::tests_steer::LITE],"live_sample_rate":1.0,"catch_up_sample_rate":0.5,"private_field":"not for clients"}))
    }))
    .route("/wham/usage",get(|h:HeaderMap|async move {
        assert_eq!(h["chatgpt-account-id"],"test-account");
        Json(json!({"account_id":"test-account","plan_type":"plus","rate_limit":{"allowed":true,"primary_window":{"used_percent":27,"limit_window_seconds":18000,"reset_at":crate::now_ms()/1000+3600}},"credits":{"balance":"0.50","has_credits":true},"rate_limit_reset_credits":{"available_count":0}}))
    }))
    .route("/wham/rate-limit-reset-credits/consume",post(|h:HeaderMap, Json(body):Json<Value>|async move {
        assert_eq!(h["chatgpt-account-id"],"test-account");
        assert_eq!(body["credit_id"],"synthetic-credit");
        assert_eq!(body.as_object().unwrap().len(),2);
        assert_eq!(body["redeem_request_id"],Uuid::from_u128(1).to_string());
        Json(json!({"code":"nothing_to_reset"}))
    }))
    .route("/backend-api/subscriptions",get(||async {Json(json!({"active_until":"2030-10-10T01:00:00Z","will_renew":true}))}))
    .route("/api/accounts/deviceauth/usercode",post(||async {Json(json!({"device_auth_id":"device","user_code":"U-123","interval":"1"}))}))
    .route("/api/accounts/deviceauth/token",post(|Json(body):Json<Value>|async move {
        assert_eq!(body["user_code"],"U-123");
        Json(json!({"authorization_code":"testcode","code_verifier":"verifier"}))
    }))
    .route("/oauth/token",post(|h:HeaderMap,body:Bytes|async move {
        assert!(!h.contains_key("authorization"));
        if h["content-type"]=="application/json" {
            let body:Value=serde_json::from_slice(&body).unwrap();
            assert_eq!(body["grant_type"],"refresh_token");
            assert_eq!(body["refresh_reason"],"proactive_expiry");
            if body["refresh_token"]=="uncertain" {LOST.fetch_add(1,Ordering::SeqCst);return Json(json!({}));}
            assert_eq!(body["refresh_token"],"old");
            RENEW.fetch_add(1,Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(40)).await;
        }else{
            let form=std::str::from_utf8(&body).unwrap();
            assert!(form.contains("code=testcode") && form.contains("grant_type=authorization_code"));
        }
        let token=tests::token_for("other");
        Json(json!({"access_token":token,"id_token":token,"refresh_token":"new"}))
    }))
}

pub(super) fn diagnostics(headers: HeaderMap, body: Bytes) -> axum::response::Response {
    use axum::response::IntoResponse;
    assert_eq!(headers["chatgpt-account-id"], "test-account");
    assert!(headers.contains_key("authorization"));
    let decoded = zstd::stream::decode_all(&body[..]).unwrap();
    let req: Value = serde_json::from_slice(&decoded).unwrap();
    assert_eq!(req["model"], "test-model");
    assert_eq!(headers["accept"], "text/event-stream");
    let input = req["input"].to_string();
    assert!(input.contains("B chat test"));
    let msg =
        json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"OK"}]});
    let done = json!({"type":"response.completed","response":{"id":"resp_admin","status":"completed","output":[msg],"usage":{"input_tokens":2,"output_tokens":1,"total_tokens":3}}});
    let delta = json!({"type":"response.output_text.delta","delta":"OK"});
    let mut data = format!("data: {delta}\n\n");
    if !input.contains("truncated") {
        data.push_str(&format!("data: {done}\n\n"));
    }
    let mut reply = data.into_response();
    // Axum sets text/plain for String. Exercise both mislabeled and absent types.
    if !input.contains("wrong type") {
        reply.headers_mut().remove("content-type");
    }
    reply
}

pub(super) async fn exercise(state: &Arc<crate::admin::AdminState>, job: &RequestJob) {
    let profiles = &state.profiles;
    let ops = &state.operations;
    let id = job.account;
    let (route, caps) = profiles
        .inspect_route(id, CancellationToken::new())
        .await
        .unwrap();
    assert!(route.same_route(&job.provider));
    assert_eq!(route.model, "test-model");
    assert_eq!(
        caps.models[0]["supportedReasoningEfforts"][0]["reasoningEffort"],
        "custom_effort"
    );
    assert_eq!(caps.supports(Feature::AudioInput, &job.model), Some(true));
    assert!(!profiles.has_ready_response(id, ops).await);
    profiles.prewarm_response(id, ops).await.unwrap();
    assert!(profiles.has_ready_response(id, ops).await);
    assert!(!profiles.start_if_needed(id).await.unwrap());
    let views = profiles.list_selected(Some(id)).await.1;
    assert_eq!(views[0].state, "ready");
    assert!(views[0].pid.is_none());
    assert_eq!(
        profiles.check_native_account(id).await.unwrap()["credentialsLoaded"],
        true
    );
    profiles.read_quota(id, ops, &route).await.unwrap();
    let q = ops.quota(id).unwrap();
    assert_eq!(q["status"], "supported");
    assert_eq!(q["windows"][0]["durationMins"], 300);
    assert_eq!(q["windows"][0]["usedPercent"], 27.0);
    let reset = crate::operations::quota::ResetRequest {
        idempotency_key: Uuid::from_u128(1),
        context: q["resetContext"].as_str().unwrap().to_owned(),
        credit_id: Some("synthetic-credit".into()),
    };
    assert_eq!(
        profiles
            .consume_quota_reset(id, ops, &route, &reset)
            .await
            .unwrap(),
        ("nothingToReset".to_owned(), true)
    );
    for case in ["missing type", "wrong type", "truncated"] {
        let (tx, mut events) = mpsc::channel(8);
        let chat = profiles
            .test_chat(
                id,
                None,
                None,
                vec![json!({"role":"user","content":format!("B chat test {case}")})],
                tx,
                CancellationToken::new(),
            )
            .await;
        assert_eq!(events.recv().await.unwrap()["type"], "test.ready");
        assert_eq!(events.recv().await.unwrap()["delta"], "OK");
        if case == "truncated" {
            assert_eq!(chat.model.unwrap_err().code, "UPSTREAM_INVALID_RESPONSE");
            assert!(events.recv().await.is_none());
        } else {
            assert_eq!(chat.model.unwrap().outcome, "completed");
            assert_eq!(events.recv().await.unwrap()["type"], "response.completed");
        }
    }
    profiles
        .refresh_subscription(id, ops, &route, true)
        .await
        .unwrap();
    let (tx, _) = mpsc::channel(1);
    let (_, mut rx) = mpsc::channel(1);
    let result = profiles
        .direct_session(job, ops, Value::Null, &mut rx, tx, CancellationToken::new())
        .await;
    assert!(matches!(result.model,Err(e) if e.code=="ENDPOINT_NOT_SUPPORTED"));
    let unsupported = Request::parse(
        json!({"model":"test-model","input":"test","access_programs":{"cyber":"standard"}}),
    )
    .unwrap();
    assert!(
        matches!(selected(profiles,job,ops,&unsupported,&unsupported.input).await,Err(e) if e.code=="INVALID_INPUT")
    );
    assert!(!profiles.has_worker(id).await);

    let other = profiles.create("other").await.unwrap().id;
    ops.register_accounts(&[(id, "synthetic".into()), (other, "other".into())])
        .unwrap();
    let generation = ops
        .set_account_proxy(
            other,
            ops.settings_revision(),
            crate::app_server_proxy::ProxyConfig {
                mode: crate::app_server_proxy::ProxyMode::Direct,
                url: String::new(),
            },
        )
        .unwrap();
    ops.finish_proxy_switch(other, generation.unwrap(), Ok(()));
    let mut config = (**profiles.transport.settings.borrow()).clone();
    config.account_ids.push(other);
    profiles.transport_settings(Some(config)).await.unwrap();
    let pending = profiles.login(other, "chatgptDeviceCode").await.unwrap();
    assert_eq!(pending["userCode"], "U-123");
    let login_id = pending["loginId"].as_str().unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let view = profiles.login_status(other, Some(login_id)).await.unwrap();
            if view["status"] != "waiting" && view["status"] != "completing" {
                assert_eq!(view["status"], "succeeded", "{view}");
                assert!(view.get("userCode").is_none());
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        profiles.credential_source(other).await.unwrap().as_deref(),
        Some("managed")
    );
    let document = |rt: &str| json!({"tokens":{"access_token":expired(),"id_token":tests::token_for("other"),"refresh_token":rt}});
    profiles
        .import_credentials(other, document("old"))
        .await
        .unwrap();
    let (a, b) = tokio::join!(
        account::credential(profiles, other, None),
        account::credential(profiles, other, None)
    );
    for c in [a, b] {
        assert_eq!(c.unwrap().refresh_token.as_deref(), Some("new"));
    }
    assert_eq!(RENEW.load(Ordering::SeqCst), 1);
    profiles
        .import_credentials(other, document("uncertain"))
        .await
        .unwrap();
    for _ in 0..2 {
        assert!(
            matches!(account::credential(profiles,other,None).await, Err(e) if e.code=="OAUTH_REFRESH_UNCERTAIN")
        );
    }
    assert_eq!(LOST.load(Ordering::SeqCst), 1);
    assert!(!profiles.has_worker(other).await);
    let mut config = (**profiles.transport.settings.borrow()).clone();
    config.account_ids.retain(|a| *a != other);
    profiles.transport_settings(Some(config)).await.unwrap();
}

//! Full local relay with an isolated registration and a loopback-only upstream.
use super::*;
use crate::admin::{AdminState, router};
use axum::{
    body::{Body, to_bytes},
    http::{HeaderMap, Request, StatusCode},
    response::IntoResponse,
    routing::get,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tower::ServiceExt;

const MODEL: &str = "gpt-6.1-sol";
const THREAD: &str = "client-key-not-for-upstream";
struct Fixture {
    state: Arc<AdminState>,
    account: Uuid,
    app: Router,
    key: String,
    server: tokio::task::JoinHandle<()>,
    catalogs: Arc<AtomicUsize>,
    limited: Arc<AtomicBool>,
    seen: mpsc::Receiver<(HeaderMap, Value)>,
    _dir: tempfile::TempDir,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn compact_output() -> Value {
    json!([{"role":"user","type":"message","content":[{"type":"input_text","text":"remember this"}]},
           {"type":"compaction","id":"cmp_synthetic","encrypted_content":"opaque_checkpoint"}])
}
impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut state = AdminState::new(4317, dir.path().join("profiles"), "a".repeat(64))
            .await
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        Arc::get_mut(&mut state).unwrap().profiles.siwc.test_url =
            Some(format!("http://{address}/v1"));
        state
            .access
            .update(
                serde_json::from_value(json!({"passwordEnabled":false,"allowPublicAccess":false}))
                    .unwrap(),
            )
            .await
            .unwrap();
        let p = &state.profiles;
        let account = p.create_with_source("test", "siwc").await.unwrap().id;
        let saved = registration(p.siwc_host().await.unwrap());
        oauth::save(&p.siwc_path(account), &json!(saved))
            .await
            .unwrap();
        let provider = p.siwc_access(account).await.unwrap().provider(MODEL);
        let ops = &state.operations;
        ops.register_accounts(&[(account, "test".into())]).unwrap();
        let revision = || ops.snapshot()["revision"].as_u64().unwrap();
        let generation = ops
            .set_account_proxy(
                account,
                revision(),
                serde_json::from_value(json!({"mode":"direct"})).unwrap(),
            )
            .unwrap()
            .unwrap();
        ops.finish_proxy_switch(account, generation, Ok(()));
        ops.set_inference_route(account, revision(), Some(provider))
            .unwrap();
        let key = ops.create_api_key(serde_json::from_value(json!({"name":"tester","groupIds":[crate::operations::DEFAULT_GROUP],"models":[MODEL]})).unwrap()).unwrap().secret;
        let app = router(state.clone(), dir.path().join("web"));
        let (tx, seen) = mpsc::channel(16);
        let turns = tx.clone();
        let catalogs = Arc::new(AtomicUsize::new(0));
        let count = catalogs.clone();
        let limited = Arc::new(AtomicBool::new(false));
        let reject = limited.clone();
        let upstream = Router::new()
            .route("/v1/models",get(move |headers:HeaderMap| async move {
                count.fetch_add(1, Ordering::SeqCst);
                assert_eq!(headers["authorization"],"Bearer synthetic_access");
                assert!(!headers.contains_key("chatgpt-account-id"));
                ([("x-codex-primary-used-percent","27.5"),("x-codex-primary-window-minutes","300"),("x-codex-primary-reset-at","2000000000")],
                 Json(json!({"models":[{"slug":"unlisted","visibility":"hide"},{"slug":MODEL,"visibility":"list","input_modalities":["text","image","audio"]}]})))
            }))
            .route("/v1/responses", post(move |headers: HeaderMap, Json(body):Json<Value>| async move {
                let mode = body["instructions"].as_str().unwrap_or_default().to_owned();
                turns.send((headers, body)).await.unwrap();
                if mode == "limited" || reject.load(Ordering::SeqCst) {
                    return (StatusCode::TOO_MANY_REQUESTS, [("retry-after","45")], Json(json!({"error":{"code":"subscription_sharing_usage_limit_exceeded", "message":"sensitive"}}))).into_response();
                }
                if mode == "limited_stream" {
                    let event = json!({"type":"response.failed","response":{"status":"failed","error":{"code":"subscription_sharing_usage_limit_exceeded","message":"sensitive"}}});
                    return ([("content-type","text/event-stream")], format!("data: {event}\n\n")).into_response();
                }
                let item = json!({"type":"message","id":"msg_test","role":"assistant","status":"completed","content":[{"type":"output_text","text":"OK","annotations":[]}]});
                let events = [json!({"type":"codex.rate_limits","rate_limits":{"secondary":{"used_percent":11.5,"window_minutes":10080,"reset_at":2000000000}}}),json!({"type":"response.output_item.done","output_index":0,"item":item}),json!({"type":"response.completed","response":{"id":"resp_test","status":"completed","output":[item],"usage":{"input_tokens":2000,"input_tokens_details":{"cached_tokens":512},"output_tokens":5,"total_tokens":2005}}})];
                if mode == "long-generation" {
                    use futures_util::StreamExt;
                    let reasoning = json!({"type":"response.reasoning_summary_text.delta","delta":"progress"});
                    let frames = futures_util::stream::iter([reasoning.clone(), reasoning, events[2].clone()])
                        .enumerate().then(|(index, event)| async move {
                            if index > 0 {
                                tokio::time::sleep(Duration::from_secs(1000)).await;
                            }
                            Ok::<_, std::convert::Infallible>(format!("data: {event}\n\n"))
                        });
                    return ([("content-type","text/event-stream")], Body::from_stream(frames)).into_response();
                }
                ([("content-type","text/event-stream"),("x-codex-primary-used-percent","35"),("x-codex-primary-window-minutes","300"),("x-codex-primary-reset-at","2000000000")],events.iter().map(|v|format!("data: {v}\n\n")).collect::<String>()).into_response()
            }))
            .route("/v1/responses/compact", post(move |headers: HeaderMap, Json(body):Json<Value>| async move {
                let mode = body["instructions"].as_str().unwrap_or_default().to_owned();
                tx.send((headers,body)).await.unwrap();
                match mode.as_str() {
                    "limited" => (StatusCode::TOO_MANY_REQUESTS, [("retry-after","45")],"sensitive").into_response(),
                    "deny" => (StatusCode::FORBIDDEN,"sensitive upstream text").into_response(),
                    "bad-tier" => (StatusCode::BAD_REQUEST,Json(json!({"error":{"code":"unsupported_value","param":"service_tier","message":"sensitive upstream text"}}))).into_response(),
                    "redirect" => axum::response::Redirect::temporary("/v1/responses").into_response(),
                    "invalid" => Json(json!({"output":[{"type":"compaction"}]})).into_response(),
                    "hang" => std::future::pending().await,
                    _ => Json(json!({"object":"response.compaction","id":"resp_compact","output":compact_output(),
                        "usage":{"input_tokens":2400,"input_tokens_details":{"cached_tokens":1024},"output_tokens":63,"total_tokens":2463}})).into_response(),
                }
            }));
        let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        Self {
            state,
            account,
            app,
            key,
            catalogs,
            limited,
            seen,
            server,
            _dir: dir,
        }
    }
    async fn post(&self, compact: bool, mut body: Value) -> axum::response::Response {
        body["model"] = json!(MODEL);
        body["prompt_cache_key"] = json!(THREAD);
        body["client_metadata"]["thread_id"] = json!(THREAD);
        body["store"] = json!(false);
        tokio::time::timeout(
            Duration::from_secs(30),
            self.app.clone().oneshot(
                Request::post(if compact {
                    "/v1/responses/compact"
                } else {
                    "/v1/responses"
                })
                .header("host", "127.0.0.1:4317")
                .header("authorization", format!("Bearer {}", self.key))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
            ),
        )
        .await
        .unwrap()
        .unwrap()
    }
    async fn call(&self, compact: bool, body: Value) -> Value {
        let result = self.post(compact, body).await;
        let bytes = to_bytes(result.into_body(), 1024 * 1024).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }
}

#[tokio::test]
async fn cold_compaction_and_trigger_use_only_plan_auth_and_no_native_controls() {
    let mut f = Fixture::new().await;
    let mut key = None;
    for endpoint in [true, false] {
        let mut input = vec![json!({"role":"user","content":"remember this", "id":THREAD,
            "agent":{"session_id":THREAD},"internal_chat_message_metadata_passthrough":{"device_id":THREAD}})];
        if !endpoint {
            input.push(json!({"type":"compaction_trigger"}));
        }
        let result = f.call(endpoint, json!({"input":input,"reasoning":{"effort":"high"},"instructions":"keep facts","metadata":{"example":"private"}})).await;
        assert_eq!(result["output"], compact_output(), "{result}");
        assert_eq!(
            result["usage"]["input_tokens_details"]["cached_tokens"],
            1024
        );
        let (headers, body) = f.seen.try_recv().unwrap();
        assert_eq!(headers["authorization"], "Bearer synthetic_access");
        assert_eq!(headers["originator"], NAME);
        assert_eq!(headers["accept"], "application/json");
        for name in [
            "chatgpt-account-id",
            "x-codex-beta-features",
            "session-id",
            "thread-id",
        ] {
            assert!(!headers.contains_key(name));
        }
        assert_eq!(body["reasoning"]["effort"], "high");
        assert_eq!(body["instructions"], "keep facts");
        assert_eq!(body["input"].as_array().unwrap().len(), 1);
        assert_eq!(body["input"][0]["role"], "user");
        for field in [
            "client_metadata",
            "metadata",
            "stream",
            "store",
            "previous_response_id",
            "parallel_tool_calls",
            "text",
        ] {
            assert!(body.get(field).is_none(), "{field}");
        }
        let id = Uuid::parse_str(body["prompt_cache_key"].as_str().unwrap()).unwrap();
        assert_eq!(*key.get_or_insert(id), id);
        assert!(!body.to_string().contains(THREAD));
        assert!(f.seen.try_recv().is_err());
    }
    assert!(f.state.profiles.response_slots.lock().await.is_empty());
}

#[tokio::test]
async fn native_compaction_normalizes_forced_and_explicit_fast_before_sending() {
    let mut f = Fixture::new().await;
    let ops = &f.state.operations;
    let key = ops.authenticate_api_key(&f.key).unwrap().key_id;
    for forced in [false, true] {
        if forced {
            ops.update_api_key(
                key,
                serde_json::from_value(json!({"revision":1,"fastMode":true})).unwrap(),
            )
            .unwrap();
        }
        for endpoint in [true, false] {
            let mut input = vec![json!({"role":"user","content":"test"})];
            if !endpoint {
                input.push(json!({"type":"compaction_trigger"}));
            }
            let tier = if forced { "default" } else { "fast" };
            let result = f
                .call(endpoint, json!({"input":input,"service_tier":tier}))
                .await;
            assert_eq!(result["output"], compact_output(), "{result}");
            assert_eq!(f.seen.try_recv().unwrap().1["service_tier"], "priority");
            assert!(f.seen.try_recv().is_err());
        }
    }
}

#[tokio::test]
async fn automatic_compaction_sse_reports_the_rejection_once_with_the_request_id() {
    let mut f = Fixture::new().await;
    let turn =
        json!({"request_kind":"compaction","compaction":{"trigger":"auto","phase":"mid_turn"}});
    let response = f
        .post(
            false,
            json!({
                "instructions":"bad-tier", "input":[{"role":"user","content":"test"}],
                "service_tier":"fast", "stream":true,
                "client_metadata":{"x-codex-turn-metadata":turn.to_string()}
            }),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let id = response.headers()["x-request-id"]
        .to_str()
        .unwrap()
        .to_owned();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let stream = std::str::from_utf8(&bytes).unwrap();
    assert!(!stream.contains("sensitive"));
    let failures: Vec<Value> = stream
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .filter(|event| event["type"] == "response.failed")
        .collect();
    assert_eq!(failures.len(), 1, "{stream}");
    let error = &failures[0]["response"]["error"];
    assert_eq!(error["code"], "UPSTREAM_REQUEST_REJECTED");
    let message = error["message"].as_str().unwrap();
    assert!(
        message.contains(&id)
            && message.contains("service_tier")
            && message.contains("unsupported_value"),
        "{message}"
    );
    assert_eq!(f.seen.try_recv().unwrap().1["service_tier"], "priority");
    assert!(f.seen.try_recv().is_err());
}

#[tokio::test]
async fn rejections_and_incomplete_compactions_never_retry_or_fall_back() {
    let mut f = Fixture::new().await;
    for (mode, code) in [
        ("invalid", "UPSTREAM_INVALID_RESPONSE"),
        ("redirect", "UPSTREAM_REQUEST_FAILED"),
        ("deny", "UPSTREAM_PERMISSION_DENIED"),
        ("bad-tier", "UPSTREAM_REQUEST_REJECTED"),
    ] {
        let result = f
            .call(
                true,
                json!({"input":"private history", "instructions":mode}),
            )
            .await;
        assert_eq!(result["error"]["code"], code, "{result}");
        if mode == "bad-tier" {
            let message = result["error"]["message"].as_str().unwrap();
            assert!(message.contains("service_tier") && message.contains("unsupported_value"));
        }
        assert!(!result.to_string().contains("sensitive"));
        assert_eq!(f.seen.try_recv().unwrap().1["instructions"], mode);
        assert!(f.seen.try_recv().is_err());
    }
}

#[tokio::test]
async fn enabling_public_access_cancels_inflight_compaction_and_blocks_new_sends() {
    let mut f = Fixture::new().await;
    let public = async {
        // Wait until the POST has left the relay, then revoke local-only access.
        f.state
            .access
            .update(
                serde_json::from_value(json!({"passwordEnabled":false,"allowPublicAccess":true}))
                    .unwrap(),
            )
            .await
            .unwrap();
    };
    let mut seen = std::mem::replace(&mut f.seen, mpsc::channel(1).1);
    let (result, ()) = tokio::join!(
        f.call(true, json!({"input":"private", "instructions":"hang"})),
        async {
            let _ = tokio::time::timeout(Duration::from_secs(5), seen.recv())
                .await
                .unwrap()
                .unwrap();
            public.await;
        }
    );
    assert_eq!(result["error"]["code"], "INVALID_INPUT", "{result}");
    let next = f.call(true, json!({"input":"private"})).await;
    assert_eq!(next["error"]["code"], "INVALID_INPUT", "{next}");
    assert!(seen.try_recv().is_err());
}

#[tokio::test]
#[ignore = "Requires BRIDGE_NATIVE_INSTALLATION; real shared SIWC app-server, local mock only"]
async fn siwc_native_compact_and_continue() {
    // The shared pool reads .cache/launch-config.json from cwd. Keep the
    // configured installation, discovery and any child paths out of this repo.
    if let Some(config) = std::env::var_os("BRIDGE_NATIVE_INSTALLATION") {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".cache")).unwrap();
        std::fs::copy(config, dir.path().join(".cache/launch-config.json")).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--nocapture",
                "siwc_native_compact_and_continue",
            ])
            .env_remove("BRIDGE_NATIVE_INSTALLATION")
            .env("SIWC_MOCK_CHILD", "1")
            .current_dir(dir.path())
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    assert_eq!(std::env::var("SIWC_MOCK_CHILD").as_deref(), Ok("1"));
    let mut f = Fixture::new().await;
    let first = json!({"role":"user","content":"remember this"});
    let turn = f
        .call(
            false,
            json!({"input":[first],"reasoning":{"effort":"high"}}),
        )
        .await;
    assert_eq!(turn["status"], "completed", "{turn}");
    let (_, original) = f.seen.try_recv().unwrap();
    assert_eq!(original["reasoning"]["effort"], "high");
    let mut history = vec![first];
    history.extend(turn["output"].as_array().unwrap().iter().cloned());
    let compact = f.call(true, json!({"input":history})).await;
    assert_eq!(compact["output"], compact_output(), "{compact}");
    let (headers, body) = f.seen.try_recv().unwrap();
    assert_eq!(headers["authorization"], "Bearer synthetic_access");
    assert_eq!(body["reasoning"]["effort"], "high", "{body}");
    assert!(original["prompt_cache_key"].is_string());
    assert_eq!(body["prompt_cache_key"], original["prompt_cache_key"]);
    let mut after = compact["output"].as_array().unwrap().clone();
    after.push(json!({"role":"user","content":"what did I say?"}));
    let followup = f
        .call(false, json!({"input":after,"reasoning":{"effort":"high"}}))
        .await;
    assert_eq!(followup["status"], "completed", "{followup}");
    assert_eq!(
        followup["usage"]["input_tokens_details"]["cached_tokens"],
        512
    );
    let (_, next) = f.seen.try_recv().unwrap();
    assert!(
        next["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["type"] == "compaction" && v["encrypted_content"] == "opaque_checkpoint"),
        "{next}"
    );
    assert!(f.seen.try_recv().is_err());
    // Exercise a plan 429 through the native error translation and scheduler.
    f.limited.store(true, Ordering::SeqCst);
    // The native turn has already started. Its terminal response.failed uses
    // the Responses error code rather than the pre-submission HTTP error.
    f.assert_limit(false, "limited", "rate_limit_exceeded")
        .await;
    f.state.profiles.stop(f.account).await.unwrap();
}

#[tokio::test]
async fn siwc_quota_is_passive_and_admin_actions_make_no_upstream_calls() {
    let mut f = Fixture::new().await;
    let ops = &f.state.operations;
    let expected = ops.configured_provider(f.account).unwrap();
    assert!(ops.quota_refresh_state(f.account).is_none());
    assert!(!ops.subscription_due(f.account, crate::now_ms(), true));
    super::super::quota::observe_notification(
        ops,
        f.account,
        &expected,
        &json!({"rateLimits":{"credits":{},"primary":{"usedPercent":101}}}),
    );
    assert_eq!(ops.quota(f.account).unwrap()["status"], "unknown");
    super::super::quota::observe_notification(
        ops,
        f.account,
        &expected,
        &json!({"rateLimits": {
        "primary":{"usedPercent":100.0,"windowDurationMins":300,"resetsAt":0},"rateLimitReachedType":"usage_limit_reached"},
        "rateLimitResetCredits":{"availableCount":1,"credits":[]}}),
    );
    let error = f
        .state
        .profiles
        .read_quota(f.account, ops, &expected)
        .await
        .unwrap_err();
    assert_eq!(error.code, "QUOTA_UNSUPPORTED");
    for (method, path, body) in [
        ("POST", "quota/refresh", json!({})),
        ("POST", "subscription/refresh", json!({})),
        (
            "POST",
            "quota/reset",
            json!({"idempotencyKey":Uuid::new_v4(),"context":"a".repeat(64)}),
        ),
        ("GET", "quota/reset/automation", json!({})),
        (
            "POST",
            "quota/reset/automation",
            json!({"enabled":true,"revision":0}),
        ),
        ("GET", "quota", json!({})),
    ] {
        let response = f
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(format!("/api/accounts/{}/{path}", f.account))
                    .header("host", "127.0.0.1:4317")
                    .header("origin", "http://127.0.0.1:4317")
                    .header("authorization", format!("Bearer {}", "a".repeat(64)))
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
        let q: Value = serde_json::from_slice(&bytes).unwrap();
        if path == "quota" {
            assert_eq!(status, StatusCode::OK);
            assert_eq!(q["status"], "supported", "{q}");
            assert_eq!(q["windows"][0]["usedPercent"], 100.0);
            assert_eq!(q["windows"][0]["reached"], false);
            assert!(q["windows"][0]["resetsAt"].is_null());
            assert_eq!(q["blocked"], false);
            assert!(q["resetCredits"].is_null() && q["resetContext"].is_null());
        } else {
            assert_eq!(status, StatusCode::BAD_REQUEST, "{path} {q}");
            assert_eq!(q["error"]["code"], "INVALID_INPUT");
        }
    }
    assert_eq!(f.catalogs.load(Ordering::SeqCst), 0);
    assert!(f.seen.try_recv().is_err());
    assert!(!f.state.profiles.has_worker(f.account).await);
}

#[tokio::test]
async fn siwc_compaction_rate_limit_does_not_infer_plan_exhaustion() {
    let mut f = Fixture::new().await;
    f.assert_limit(true, "limited", "UPSTREAM_RATE_LIMITED")
        .await;
}

impl Fixture {
    async fn assert_limit(&mut self, compact: bool, mode: &str, expected_code: &str) {
        let before = self.state.operations.quota(self.account).unwrap();
        let result = self
            .call(compact, json!({"input":"hello", "instructions":mode}))
            .await;
        assert_eq!(result["error"]["code"], expected_code, "{result}");
        if expected_code == "rate_limit_exceeded" {
            assert_eq!(result["object"], "response");
            assert_eq!(result["status"], "failed");
        }
        assert!(
            result["error"]["message"]
                .as_str()
                .unwrap()
                .contains("应用")
        );
        assert!(!result.to_string().contains("sensitive"));
        let ops = &self.state.operations;
        let q = ops.quota(self.account).unwrap();
        assert_eq!(q["blocked"], false);
        assert_eq!(q["checkedAt"], before["checkedAt"]);
        assert_eq!(
            q["windows"].as_array().unwrap().len(),
            before["windows"].as_array().unwrap().len()
        );
        assert!(q["retryAt"].is_null());
        assert!(ops.requested_quota_refreshes().is_empty());
        assert_eq!(ops.snapshot()["accounts"][0]["health"]["state"], "cooling");
        assert!(self.seen.try_recv().is_ok());
        assert!(self.seen.try_recv().is_err());
    }
}

#[tokio::test]
async fn siwc_b_in_process_keeps_reasoning_past_thirty_minutes() {
    use futures_util::StreamExt;
    let mut f = Fixture::new().await;
    f.state.profiles.transport_settings(Some(serde_json::from_value(json!({
        "enabled":true,"accountIds":[f.account],"revision":0,"mode":"sse","userAgent":"Example/2.0"
    })).unwrap())).await.unwrap();
    let response = f
        .post(
            false,
            json!({"input":"hello","instructions":"long-generation","stream":true}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body().into_data_stream();
    let start = tokio::time::Instant::now();
    for expected in [
        "response.reasoning_summary_text.delta",
        "response.reasoning_summary_text.delta",
        "response.completed",
    ] {
        let frame = tokio::time::timeout(Duration::from_secs(5), body.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let frame = String::from_utf8_lossy(&frame);
        assert!(frame.contains(expected), "{frame}");
        if expected != "response.completed" {
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(1001)).await;
            tokio::time::resume();
        }
    }
    assert!(start.elapsed() > Duration::from_secs(1800));
    assert!(body.next().await.is_none());
    assert!(f.seen.try_recv().is_ok());
    assert!(f.seen.try_recv().is_err());
    assert_eq!(f.state.operations.snapshot()["active"], 0);
}

#[tokio::test]
#[ignore = "Requires the B transport overlay; uses loopback fixtures only"]
async fn siwc_b_in_process_limits() {
    for mode in ["limited", "limited_stream"] {
        let mut f = Fixture::new().await;
        f.state.profiles.transport_settings(Some(serde_json::from_value(json!({"enabled":true,"accountIds":[f.account],"revision":0,"mode":"ws","userAgent":"Example/2.0"})).unwrap())).await.unwrap();
        f.assert_limit(false, mode, "UPSTREAM_RATE_LIMITED").await;
    }
}

#[tokio::test]
#[ignore = "Requires the B transport overlay; uses loopback fixtures only"]
async fn siwc_b_in_process() {
    let mut f = Fixture::new().await;
    let p = &f.state.profiles;
    let settings = p.transport_settings(None).await.unwrap();
    assert!(
        settings["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["id"] == json!(f.account))
    );
    p.transport_settings(Some(serde_json::from_value(json!({"enabled":true,"accountIds":[f.account],"revision":0,"mode":"ws","userAgent":"Example/2.0"})).unwrap())).await.unwrap();
    let (provider, caps) = p
        .inspect_route(f.account, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(provider.model, MODEL);
    assert!(provider.is_siwc());
    assert_eq!(f.catalogs.load(Ordering::SeqCst), 1);
    assert_eq!(
        f.state.operations.quota(f.account).unwrap()["status"],
        "unknown"
    );
    assert_eq!(caps.models.len(), 1);
    assert_eq!(caps.models[0]["inputModalities"], json!(["text", "image"]));
    assert!(f.seen.try_recv().is_err());
    let first = json!({"role":"user","content":"hello"});
    let turn = f
        .call(
            false,
            json!({"input":[first],"reasoning":{"effort":"high"}}),
        )
        .await;
    assert_eq!(turn["status"], "completed", "{turn}");
    let (headers, body) = f.seen.try_recv().unwrap();
    assert_eq!(headers["authorization"], "Bearer synthetic_access");
    assert_eq!(headers["originator"], NAME);
    for field in [
        "chatgpt-account-id",
        "x-codex-installation-id",
        "content-encoding",
    ] {
        assert!(!headers.contains_key(field));
    }
    assert_eq!(body["store"], false);
    assert_eq!(body["stream"], true);
    assert_eq!(body["reasoning"]["effort"], "high");
    assert!(body.get("client_metadata").is_none());
    let quota = f.state.operations.quota(f.account).unwrap();
    let windows = quota["windows"].as_array().unwrap();
    assert!(
        windows
            .iter()
            .any(|w| w["window"] == "primary" && w["usedPercent"] == 35.0)
    );
    assert!(
        windows
            .iter()
            .any(|w| w["window"] == "secondary" && w["usedPercent"] == 11.5)
    );
    let mut history = vec![first];
    history.extend(turn["output"].as_array().unwrap().iter().cloned());
    let compact = f.call(true, json!({"input":history})).await;
    assert_eq!(compact["output"], compact_output(), "{compact}");
    let (_, cp) = f.seen.try_recv().unwrap();
    assert!(body["prompt_cache_key"].is_string());
    assert_eq!(cp["prompt_cache_key"], body["prompt_cache_key"]);
    let mut next = compact["output"].as_array().unwrap().clone();
    next.push(json!({"role":"user","content":"continue"}));
    let result = f.call(false, json!({"input":next})).await;
    assert_eq!(result["status"], "completed", "{result}");
    let (_, next) = f.seen.try_recv().unwrap();
    assert_eq!(next["input"][1]["encrypted_content"], "opaque_checkpoint");
    let with_tool = f.call(false, json!({"input":"tool request","tools":[{"type":"function","name":"lookup","parameters":{"type":"object","properties":{}}}]})).await;
    assert_eq!(with_tool["status"], "completed", "{with_tool}");
    let (_, tools) = f.seen.try_recv().unwrap();
    assert_eq!(tools["input"][0]["type"], "additional_tools");
    assert_eq!(tools["input"][0]["tools"][0]["name"], "lookup");
    assert_eq!(tools["tools"], json!([]));
    let (tx, mut rx) = mpsc::channel(16);
    let test = p
        .test_chat(
            f.account,
            None,
            None,
            vec![json!({"role":"user","content":"test"})],
            tx,
            CancellationToken::new(),
        )
        .await;
    assert!(test.error().is_none(), "{:?}", test.error());
    assert_eq!(rx.try_recv().unwrap()["type"], "test.ready");
    assert!(f.seen.try_recv().is_ok());
    assert!(!p.has_worker(f.account).await);
    assert!(f.seen.try_recv().is_err());
}

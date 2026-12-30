//! A verified desktop sample over the real authenticated Responses router.
use super::*;
use axum::response::{IntoResponse, Response};

static SAMPLES: AtomicUsize = AtomicUsize::new(0);
use super::super::tests_accounts::NATIVE_UA;
pub(super) const NATIVE_INSTALL: &str = "96cb0618-83a0-4101-962d-a9d989ffbe20";
const WINDOW: &str = "01910fd4-628c-773f-90da-b0d7161b2483";
const NATIVE_THREAD: &str = "62b447d7-de88-437e-876b-4840906f315a";
const NATIVE_TURN: &str = "6a2287f8-66a3-4e3d-a3cb-6522e3c4ec08";
pub(super) fn reply(headers: &HeaderMap, bytes: &Bytes) -> Response {
    let body: Value =
        serde_json::from_slice(&zstd::stream::decode_all(&bytes[..]).unwrap()).unwrap();
    let event = verify(headers, &body, "catch_up");
    // The real service can omit Content-Type. Do not discard reported usage.
    let mut response = format!("data: {event}\n\n").into_response();
    response.headers_mut().remove("content-type");
    response
}
pub(super) fn upgrade(
    ws: axum::extract::ws::WebSocketUpgrade,
    headers: HeaderMap,
    handshake: &Value,
) -> Response {
    if handshake["prediction_trigger"] == "catch_up" {
        return StatusCode::UPGRADE_REQUIRED.into_response();
    }
    ws.on_upgrade(move |mut socket| async move {
        use axum::extract::ws::Message;
        let Some(Ok(Message::Text(raw))) = socket.recv().await else {
            panic!("missing prediction frame")
        };
        let frame: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(frame["type"], "response.create");
        let event = verify(&headers, &frame, "live");
        // A dropped connection after submission must not initiate HTTP replay.
        match SAMPLES.load(Ordering::SeqCst) {
            3 => return,
            4 => {
                let id = "resp_prediction_stop";
                let created = json!({"type":"response.created","response":{"id":id,"status":"in_progress","output":[]}});
                socket.send(Message::Text(created.to_string().into())).await.unwrap();
                let Some(Ok(Message::Text(command))) = socket.recv().await else {
                    panic!("missing interrupt for prediction")
                };
                assert_eq!(serde_json::from_str::<Value>(&command).unwrap(),
                    json!({"type":"response.interrupt","response_id":id,"mode":"discard_partial_items"}));
                for event in [
                    json!({"type":"response.interrupt.accepted","response_id":id}),
                    json!({"type":"response.incomplete","response":{"id":id,"status":"incomplete",
                        "incomplete_details":{"reason":"interrupted"},"output":[]}}),
                ] {
                    socket.send(Message::Text(event.to_string().into())).await.unwrap();
                }
                return;
            }
            _ => {}
        }
        socket
            .send(Message::Text(event.to_string().into()))
            .await
            .unwrap();
    })
}
fn verify(headers: &HeaderMap, body: &Value, trigger: &str) -> Value {
    let metadata = &body["client_metadata"]["x-codex-turn-metadata"];
    assert_eq!(headers["x-codex-turn-metadata"], metadata.as_str().unwrap());
    let turn: Value = serde_json::from_str(metadata.as_str().unwrap()).unwrap();
    assert_eq!(turn["prediction_source_thread_id"], NATIVE_THREAD);
    assert_eq!(turn["prediction_source_turn_id"], NATIVE_TURN);
    assert_eq!(turn["prediction_trigger"], trigger);
    assert_eq!(turn["history_initialization"], "warm_fork");
    assert_eq!(turn["forked_from_thread_id"], NATIVE_THREAD);
    assert_eq!(
        body["client_metadata"]["x-codex-installation-id"],
        turn["installation_id"]
    );
    if turn["context_window_id"] == WINDOW {
        assert_ne!(turn["installation_id"], NATIVE_INSTALL);
    } else {
        assert_eq!(headers[USER_AGENT], NATIVE_UA);
        assert_eq!(headers["originator"], "Codex Desktop");
        assert_eq!(turn["installation_id"], NATIVE_INSTALL);
        assert_eq!(body["client_metadata"]["originator"], "Codex Desktop");
    }
    assert_eq!(headers["session-id"], NATIVE_THREAD);
    assert_eq!(body["prompt_cache_key"], NATIVE_THREAD);
    assert_eq!(turn["session_id"], turn["thread_id"]);
    assert_eq!(turn["thread_id"], body["client_metadata"]["session_id"]);
    assert_ne!(turn["thread_id"], NATIVE_THREAD);
    assert_ne!(turn["turn_id"], NATIVE_TURN);
    assert_eq!(turn["root_turn_id"], turn["turn_id"]);
    assert_eq!(body["text"]["verbosity"], "low");
    assert_eq!(body["service_tier"], "priority");
    assert!(body.get("previous_response_id").is_none());
    assert!(body["client_metadata"].get(identity::TURN_STATE).is_none());
    assert!(!body.to_string().contains("local-only"));
    assert_eq!(body["store"], false);
    assert_eq!(body["tools"], json!([]));
    assert_eq!(body["tool_choice"], "none");
    assert_eq!(
        body["input"][2]["content"][0]["text"],
        "synthetic next message"
    );
    SAMPLES.fetch_add(1, Ordering::SeqCst);
    json!({"type":"response.completed","response":{"id":"resp_predict","status":"completed",
        "output":[{"type":"message","id":"msg_predict","role":"assistant","content":[{"type":"output_text","text":"{\"suggestion\":null}"}]}],
        "usage":{"input_tokens":50,"input_tokens_details":{"cached_tokens":48},"output_tokens":8,"total_tokens":58}}})
}
pub(super) async fn exercise(
    state: &Arc<crate::admin::AdminState>,
    job: &RequestJob,
    app: &Router,
    secret: &str,
    backend: Option<Arc<crate::backend::Backend>>,
) {
    SAMPLES.store(0, Ordering::SeqCst);
    let parent = Uuid::new_v4();
    let turn = Uuid::new_v4();
    let child = Uuid::new_v4();
    let source_meta =
        json!({"thread_id":parent,"session_id":parent,"turn_id":turn,"request_kind":"turn"});
    let question =
        json!({"type":"message","role":"user","content":[{"type":"input_text","text":"question"}]});
    let answer = json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"}]});
    let body = json!({"model":"test-model","text":{"verbosity":"low"},"service_tier":"priority","input":[question],"client_metadata":{"x-codex-turn-metadata":source_meta.to_string()}});
    let mut src = Request::parse(body.clone()).unwrap();
    src.official_identity =
        Some(crate::responses::affinity::identity::Body::parse(&body).resolve(Default::default()));
    let response = json!({"output":[answer]});
    if let Some(backend) = backend {
        let mut summary = crate::upstream::summary(&response, None);
        summary.thread_id = NATIVE_THREAD.into();
        summary.turn_id = NATIVE_TURN.into();
        src.record_native_parent(&backend, &summary);
        // Generation must still use the source identity after its worker exits.
        backend.stop().await.unwrap();
    } else {
        src.official_turn
            .set(crate::responses::PredictionParent {
                thread: NATIVE_THREAD.parse().unwrap(),
                turn: NATIVE_TURN.parse().unwrap(),
                session: NATIVE_THREAD.parse().unwrap(),
                origin: crate::responses::PredictionOrigin::Official(
                    codex_protocol::ContextWindowId::Text(WINDOW.into()),
                ),
            })
            .ok()
            .unwrap();
    }
    let register = || {
        let source = state
            .profiles
            .prediction_source(job, &src, &src.input, &response)
            .unwrap();
        state.profiles.remember_prediction_source(source);
    };
    register();
    let meta = json!({"thread_id":child,"session_id":child,"turn_id":Uuid::new_v4(),"request_kind":"turn",
        "history_initialization":"warm_fork","forked_from_thread_id":parent,"thread_source":"composer_predictions",
        "turn_trigger":"composer_predictions","prediction_source_thread_id":parent,"prediction_source_turn_id":turn,
        "prediction_trigger":"catch_up","other":"local-only"});
    let sample = json!({"model":"test-model","text":{"verbosity":"low"},"service_tier":"priority","reasoning":{"effort":"high"},"input":[question,answer,{"role":"user","content":"synthetic next message"}],
        "client_metadata":{"x-codex-installation-id":"local-only", "x-codex-turn-metadata":meta.to_string()}});
    let send = |value: Value| {
        app.clone().oneshot(
            HttpRequest::post("/v1/responses")
                .header("host", "127.0.0.1:4317")
                .header(AUTHORIZATION, format!("Bearer {secret}"))
                .header("content-type", "application/json")
                .header("user-agent", "local-only/9.9")
                .body(Body::from(value.to_string()))
                .unwrap(),
        )
    };
    let mut spoof = sample.clone();
    spoof["input"][2]["content"] = json!("unrelated");
    let mut edited = sample.clone();
    edited["input"][1]["content"][0]["text"] = json!("edited");
    for body in [spoof, edited] {
        assert_eq!(send(body).await.unwrap().status(), StatusCode::CONFLICT);
    }
    assert_eq!(SAMPLES.load(Ordering::SeqCst), 0);
    let result = send(sample.clone()).await.unwrap();
    assert_eq!(result.status(), StatusCode::OK);
    let value: Value =
        serde_json::from_slice(&to_bytes(result.into_body(), 8192).await.unwrap()).unwrap();
    assert_eq!(value["usage"]["output_tokens"], 8);
    assert_eq!(value["usage"]["input_tokens_details"]["cached_tokens"], 48);
    assert_eq!(
        send(sample.clone()).await.unwrap().status(),
        StatusCode::CONFLICT
    );
    assert_eq!(SAMPLES.load(Ordering::SeqCst), 1);
    let mut live = sample;
    let mut live_meta = meta;
    live_meta["prediction_trigger"] = json!("live");
    live["client_metadata"]["x-codex-turn-metadata"] = Value::String(live_meta.to_string());
    register();
    let result = send(live.clone()).await.unwrap();
    assert_eq!(result.status(), StatusCode::OK);
    assert_eq!(SAMPLES.load(Ordering::SeqCst), 2);
    register();
    assert!(!send(live.clone()).await.unwrap().status().is_success());
    assert_eq!(SAMPLES.load(Ordering::SeqCst), 3);
    register();
    tokio::time::timeout(
        Duration::from_secs(5),
        interrupt(state.clone(), secret, live),
    )
    .await
    .unwrap();
    assert_eq!(SAMPLES.load(Ordering::SeqCst), 4);
}

async fn interrupt(state: Arc<crate::admin::AdminState>, secret: &str, mut frame: Value) {
    use crate::network::{AccessPolicy, client_router};
    use futures_util::SinkExt;
    use tokio_tungstenite::{
        connect_async,
        tungstenite::{Message, client::IntoClientRequest},
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = client_router(
        state,
        AccessPolicy::new(&[format!("http://{addr}/v1")], &[]).unwrap(),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut req = format!("ws://{addr}/v1/responses")
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert(AUTHORIZATION, format!("Bearer {secret}").parse().unwrap());
    let (mut socket, _) = connect_async(req).await.unwrap();
    frame["type"] = json!("response.create");
    socket
        .send(Message::Text(frame.to_string().into()))
        .await
        .unwrap();
    let mut ack = false;
    let mut terminal = false;
    while !ack || !terminal {
        let msg = socket.next().await.unwrap().unwrap();
        let event: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
        match event["type"].as_str().unwrap() {
            "response.created" => {
                let stop = json!({"type":"response.interrupt","response_id":event["response"]["id"],"mode":"discard_partial_items"});
                socket
                    .send(Message::Text(stop.to_string().into()))
                    .await
                    .unwrap();
            }
            "response.interrupt.accepted" => ack = true,
            "response.incomplete" => terminal = true,
            _ => panic!("unexpected prediction event: {event}"),
        }
    }
    socket.close(None).await.unwrap();
    task.abort();
}

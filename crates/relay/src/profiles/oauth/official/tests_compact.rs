//! Downstream HTTP/SSE, two samples on the same synthetic upstream socket.
use super::*;
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::ws::{Message, WebSocket},
    http::Request as HttpRequest,
};
use serde_json::json;
use tower::ServiceExt;

async fn receive(ws: &mut WebSocket) -> Value {
    let Some(Ok(Message::Text(text))) = ws.recv().await else {
        panic!("expected a WS frame")
    };
    serde_json::from_str(&text).unwrap()
}
fn answer() -> Value {
    json!({"type":"message","role":"assistant","id":"msg_cache_test","content":[{"type":"output_text","text":"answer"}]})
}
pub(super) async fn upstream(mut ws: WebSocket, close: bool) {
    let first = receive(&mut ws).await;
    assert!(first.get("previous_response_id").is_none());
    let reply = json!({"type":"response.completed","response":{"id":"resp_before_compact","status":"completed","output":[answer()],"usage":{"input_tokens":340000,"output_tokens":3,"total_tokens":340003}}});
    ws.send(Message::Text(reply.to_string().into()))
        .await
        .unwrap();
    let next = receive(&mut ws).await;
    assert_eq!(next["type"], "response.create");
    assert_eq!(next["previous_response_id"], "resp_before_compact");
    assert_eq!(next["input"], json!([{"type":"compaction_trigger"}]));
    assert_eq!(next["prompt_cache_key"], first["prompt_cache_key"]);
    for field in [
        "model",
        "tools",
        "tool_choice",
        "parallel_tool_calls",
        "reasoning",
        "text",
        "include",
        "store",
        "stream",
    ] {
        assert_eq!(first.get(field), next.get(field), "{field}");
    }
    let meta = &next["client_metadata"];
    assert_eq!(meta["thread_id"], first["client_metadata"]["thread_id"]);
    assert_eq!(meta["turn_id"], first["client_metadata"]["turn_id"]);
    assert_eq!(meta[identity::TURN_STATE], "private-socket-state");
    assert!(!next.to_string().contains("caller-state"));
    let turn: Value =
        serde_json::from_str(meta["x-codex-turn-metadata"].as_str().unwrap()).unwrap();
    assert_eq!(turn["request_kind"], "compaction");
    if close {
        return;
    }
    for event in [
        json!({"type":"response.metadata","headers":{"x-codex-turn-state":"private-hidden"}}),
        json!({"type":"response.completed","response":{"id":"resp_compact_ws","client_metadata":{"test":"private-hidden"},"status":"completed","output":[{"type":"compaction","encrypted_content":"ws-cipher"}],"usage":{"input_tokens":340003,"output_tokens":4,"total_tokens":340007,"input_tokens_details":{"cached_tokens":339968}}}}),
    ] {
        ws.send(Message::Text(event.to_string().into()))
            .await
            .unwrap();
    }
}
async fn post(app: &Router, secret: &str, payload: &Value) -> String {
    let req = HttpRequest::post("/v1/responses")
        .header("host", "127.0.0.1:4317")
        .header(AUTHORIZATION, format!("Bearer {secret}"))
        .header("content-type", "application/json")
        .body(Body::from(payload.to_string()))
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}
pub(super) async fn standalone(app: &Router, secret: &str) {
    // Match generation's projection of ciphertext and tool schemas even
    // when the HTTP compaction has no matching generation socket.
    let body = json!({"model":"test-model", "instructions":"standalone privacy check",
        "tools":[{"type":"function","name":"lookup", "device_id":"private-caller",
            "parameters":{"type":"object","properties":{"user_id":{"type":"string"}}}}],
        "input":[{"role":"user", "id":"private-caller", "encrypted_content":"opaque-message",
            "agent":{"id":"private-caller"}, "internal_chat_message_metadata_passthrough":{"turn_id":"private-caller"},
            "content":[{"type":"input_text","text":"keep","annotations":[{"user":"private-caller"}]}]},
            {"type":"compaction_trigger"}]});
    let result = post(app, secret, &body).await;
    assert!(result.contains("cmp_test"), "{result}");
}

pub(super) async fn exercise(app: &Router, secret: &str) {
    for close in [false, true] {
        let session = Uuid::new_v4().to_string();
        let user = json!({"type":"message","role":"user","content":[{"type":"input_text","text":"long input"}]});
        let mut request = json!({"model":"test-model","stream":true,"store":false,"prompt_cache_key":session,
            "client_metadata":{"session_id":session,"thread_id":session,"turn_id":"same-turn","x-codex-turn-state":"caller-state"},"input":[user]});
        let out = post(app, secret, &request).await;
        assert!(out.contains("resp_before_compact"), "{out}");
        request["input"] = json!([user,answer(),{"type":"compaction_trigger"}]);
        request["client_metadata"]["x-codex-turn-metadata"]=json!(json!({"request_kind":"compaction","turn_id":"same-turn","compaction":{"trigger":"auto","reason":"context_limit","phase":"mid_turn"}}).to_string());
        if !close {
            let mut edited = request.clone();
            edited["input"][0]["content"][0]["text"] = json!("edited");
            let fallback = post(app, secret, &edited).await;
            assert!(fallback.contains("cmp_test"), "{fallback}");
            let mut altered = request.clone();
            altered["instructions"] = json!("other");
            assert!(post(app, secret, &altered).await.contains("cmp_test"));
        }
        let out = post(app, secret, &request).await;
        assert!(!out.contains("private-") && !out.contains("response.metadata"));
        assert!(!out.contains("cmp_test"), "unexpected HTTP replay: {out}");
        if close {
            assert!(!out.contains("response.completed"), "{out}");
        } else {
            assert!(
                out.contains("response.output_item.done")
                    && out.contains("ws-cipher")
                    && out.contains("response.completed"),
                "{out}"
            );
        }
    }
}

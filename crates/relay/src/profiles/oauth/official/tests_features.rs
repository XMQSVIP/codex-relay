use super::*;
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Request as HttpRequest, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::json;
use tower::ServiceExt;
const MCP: &str = "/v1/openai/backend-api/ps/mcp";
const URL: &str = "https://storage.invalid/clip?signature=test";
const TASK: &str = "ag_0123456789abcdef0123456789abcdef";

async fn mcp(headers: HeaderMap, Json(v): Json<Value>) -> Response {
    if v["method"] == "initialize" {
        return ([("mcp-session-id","test-session")],Json(json!({"jsonrpc":"2.0","id":0,"result":{"protocolVersion":"2025-06-18","serverInfo":{"name":"test"}}}))).into_response();
    }
    assert_eq!(headers["mcp-session-id"], "test-session");
    match v["method"].as_str().unwrap(){
        "notifications/initialized"=>StatusCode::ACCEPTED.into_response(),
        "tools/list"=>Json(json!({"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"video_understanding.get_metadata"},{"name":"other.unknown"}]}})).into_response(),
        "tools/call"=>{
            let params=&v["params"];
            assert!(params["_meta"]["_codex_apps"]["resource_uri"].is_string());
            let data=match params["name"].as_str().unwrap(){
                "video_understanding.get_metadata"=>json!({"duration":8}),
                "sound.generate_audio"=>json!({"task_id":TASK}),
                "sound.get_audio_result"=>json!({"status":"pending"}),
                _=>panic!("unexpected tool")
            };
            let reply=json!({"jsonrpc":"2.0","id":2,"result":{"structuredContent":data}});
            ([("content-type","text/event-stream")],format!("data: {reply}\n\n")).into_response()
        },
        _=>panic!("unexpected method")
    }
}
pub(super) fn routes() -> Router {
    Router::new()
        .route(
            "/realtime/calls/rtc_test",
            axum::routing::get(|ws: axum::extract::ws::WebSocketUpgrade| async move {
                ws.on_upgrade(|mut socket| async move {
                    if let Some(Ok(message)) = socket.recv().await {
                        socket.send(message).await.unwrap();
                    }
                })
            }),
        )
        .route(
            "/alpha/search",
            post(|Json(v): Json<Value>| async move {
                assert_eq!(v["model"], "test-model");
                assert!(Uuid::parse_str(v["id"].as_str().unwrap()).is_ok());
                assert!(!v.to_string().contains("private-caller"));
                assert_eq!(v["commands"]["search_query"][0]["q"], "test");
                Json(json!({"id":v["id"],"output":"result"}))
            }),
        )
        .route(
            "/files",
            post(|headers: HeaderMap, Json(v): Json<Value>| async move {
                assert!(
                    headers["authorization"]
                        .to_str()
                        .unwrap()
                        .starts_with("Bearer e30.")
                );
                assert_eq!(v["file_name"], "media.mp4");
                Json(json!({"file_id":"file_mock","upload_url":"https://storage.invalid/upload"}))
            }),
        )
        .route(
            "/files/file_mock/uploaded",
            post(|| async { Json(json!({"status":"success","download_url":URL})) }),
        )
        .route(
            "/ps/mcp",
            post(mcp).delete(|| async { StatusCode::NO_CONTENT }),
        )
        .route(
            "/codex/realtime/calls",
            post(|Json(v): Json<Value>| async move {
                assert_eq!(v["session"]["model"], "test-model");
                assert!(v["session"].get("id").is_none());
                assert_eq!(v["session"]["instructions"], "keep");
                assert!(!v.to_string().contains("private-caller"));
                (
                    StatusCode::CREATED,
                    [("location", "/v1/live/rtc_test")],
                    "v=0\r\nanswer",
                )
            }),
        )
        .route(
            "/realtime/calls/rtc_test/hangup",
            post(|| async { StatusCode::NO_CONTENT }),
        )
}
async fn send(app: &Router, secret: &str, path: &str, v: Value, ok: bool) -> Value {
    let req = HttpRequest::post(path)
        .header("host", "127.0.0.1:4317")
        .header("authorization", format!("Bearer {secret}"))
        .header("content-type", "application/json")
        .header("user-agent", "DownstreamClient/1.0")
        .body(Body::from(v.to_string()))
        .unwrap();
    let reply = app.clone().oneshot(req).await.unwrap();
    let status = reply.status();
    if status == StatusCode::CREATED {
        assert_eq!(reply.headers()["location"], "/v1/realtime/calls/rtc_test");
    }
    let bytes = to_bytes(reply.into_body(), 65536).await.unwrap();
    assert_eq!(status.is_success(), ok, "{path}: {status} {bytes:?}");
    serde_json::from_slice(&bytes).unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes)))
}
fn call(name: &str, args: Value) -> Value {
    json!({"jsonrpc":"2.0","method":"tools/call","id":42,"params":{"name":name,"arguments":args}})
}
async fn sideband(state: Arc<crate::admin::AdminState>, secret: &str) {
    use crate::network::{AccessPolicy, client_router};
    use futures_util::{SinkExt, StreamExt};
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
    let mut req = format!("ws://{addr}/v1/realtime/calls/rtc_test")
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("authorization", format!("Bearer {secret}").parse().unwrap());
    let (mut socket, _) = connect_async(req).await.unwrap();
    let text = json!({"type":"session.update","session":{"model":"test-model"}}).to_string();
    socket
        .send(Message::Text(text.clone().into()))
        .await
        .unwrap();
    assert_eq!(
        socket.next().await.unwrap().unwrap().to_text().unwrap(),
        text
    );
    task.abort();
}
pub(super) async fn exercise(app: &Router, secret: &str, state: Arc<crate::admin::AdminState>) {
    let post = |path: &'static str, v, ok| send(app, secret, path, v, ok);
    let result = post("/v1/alpha/search",json!({"id":"private-caller","user":"private-caller","metadata":{"tag":"private-caller"},"model":"test-model","commands":{"search_query":[{"q":"test"}]},"input":[{"role":"user","content":"x"}]}),true).await;
    assert_eq!(result["id"], "private-caller");
    let compact = post(
        "/v1/responses/compact",
        json!({"model":"test-model","input":[{"role":"user","content":"compact me"}]}),
        true,
    )
    .await;
    assert_eq!(compact["output"][0]["encrypted_content"], "opaque");
    let file = post(
        "/v1/openai/backend-api/files",
        json!({"file_name":"private-caller.mp4","file_size":10,"use_case":"codex"}),
        true,
    )
    .await;
    assert_eq!(file["file_id"], "file_mock");
    let metadata = |url| {
        call(
            "video_understanding.get_metadata",
            json!({"path":{"file_id":"file_mock","download_url":url}}),
        )
    };
    post(MCP, metadata(URL), false).await;
    post(
        "/v1/openai/backend-api/files/file_mock/uploaded",
        json!({}),
        true,
    )
    .await;
    post(MCP, metadata("https://example.invalid/other"), false).await;
    post(MCP, call("other.unknown", json!({})), false).await;
    let list = post(
        MCP,
        json!({"jsonrpc":"2.0","method":"tools/list","id":3}),
        true,
    )
    .await;
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 1);
    let info = post(MCP, metadata(URL), true).await;
    assert_eq!(info["id"], 42);
    assert_eq!(info["result"]["structuredContent"]["duration"], 8);
    let result = call("sound.get_audio_result", json!({"task_id":TASK}));
    post(MCP, result.clone(), false).await;
    post(
        MCP,
        call(
            "sound.generate_audio",
            json!({"caption":"rain","seconds":4}),
        ),
        true,
    )
    .await;
    let other = state
        .operations
        .create_api_key(
            serde_json::from_value(
                json!({"name":"other","groupIds":[crate::operations::DEFAULT_GROUP]}),
            )
            .unwrap(),
        )
        .unwrap();
    send(app, &other.secret, MCP, result.clone(), false).await;
    send(app, &other.secret, MCP, metadata(URL), false).await;
    post(MCP, result, true).await;
    let sdp = post(
        "/v1/realtime/calls",
        json!({"sdp":"v=0\r\n","session":{"id":"downstream","model":"test-model","instructions":"keep","client_metadata":{"id":"private-caller"},"userId":"private-caller"}}),
        true,
    )
    .await;
    assert_eq!(sdp, "v=0\r\nanswer");
    tokio::time::timeout(Duration::from_secs(5), sideband(state, secret))
        .await
        .unwrap();
    let hangup = "/v1/realtime/calls/rtc_test/hangup";
    post(hangup, json!({}), true).await;
    post(hangup, json!({}), false).await;
}

#[test]
fn hosted_tools_and_replay_search_are_distinct() {
    fn frame(request: &Request) -> Value {
        let turn = identity::Turn::fresh(Uuid::new_v4());
        let api = protocol::provider("https://example.invalid".into(), Default::default());
        let mut options = protocol::Options::new(request);
        options.replay_search(&request.input);
        serde_json::from_str(&options.frame(&api, &request.input, None, &turn).unwrap()).unwrap()
    }
    let mut mixed = Request::parse(json!({"model":"test-model","input":[
        {"type":"reasoning","summary":[],"encrypted_content":"from-other-account"},
        {"type":"reasoning","summary":[],"encrypted_content":"current-account"},
        {"role":"user","content":"continue"}
    ]}))
    .unwrap();
    mixed.omitted.omit_test_item(&mixed.input[0]);
    let wire = frame(&mixed);
    assert_eq!(wire["input"].as_array().unwrap().len(), 2);
    assert_eq!(wire["input"][0]["encrypted_content"], "current-account");
    assert_eq!(mixed.input.len(), 3);
    let request=Request::parse(json!({"model":"test-model","input":"user","tools":[{"type":"web_search_preview"},{"type":"image_generation"}],"service_tier":"ultrafast","reasoning":{"effort":"custom_effort"}})).unwrap();
    let v = frame(&request);
    assert_eq!(v["tools"][0]["type"], "web_search");
    assert_eq!(v["tools"][1]["type"], "image_generation");
    assert_eq!(v["service_tier"], "ultrafast");
    assert_eq!(v["reasoning"]["effort"], "custom_effort");
    let history = json!([
        {"type":"web_search_call","id":"ws_example","status":"completed","action":{"type":"search","query":"test"}},
        {"type":"image_generation_call","status":"completed","result":tests_media::FRAME.split_once(',').unwrap().1},
        {"role":"user","content":"explain"}
    ]);
    let replay = Request::parse(json!({"model":"test-model","input":history})).unwrap();
    let v = frame(&replay);
    assert_eq!(
        v["tools"],
        json!([{"type":"web_search","external_web_access":false}])
    );
    assert_eq!(v["tool_choice"], "none");
    assert_eq!(v["input"][0]["action"], history[0]["action"]);
    assert_eq!(v["input"][1]["result"], history[1]["result"]);
    let mut options = json!({});
    standalone::repair_compaction(&mut options, &replay.input);
    assert_eq!(options["tools"], v["tools"]);
    assert!(
        wire::validate_hosted(
            &json!({"type":"image_generation_call","status":"completed","result":"broken"})
        )
        .is_err()
    );
}

//! End-to-end: real downstream WS through admission to a synthetic OAuth endpoint.
use super::*;
use axum::{
    body::{Body, Bytes},
    extract::ws::{Message as Out, WebSocket},
    response::Response,
};
use futures_util::SinkExt;
use serde_json::json;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};
pub(super) const LITE: &str = "gpt-6.3-astra";
fn message(text: &str) -> Value {
    json!({"id":format!("msg_{text}"),"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]})
}
fn created(id: &str) -> Value {
    json!({"type":"response.created","sequence_number":0,"response":{"id":id,"status":"in_progress","output":[]}})
}
fn end(id: &str, text: &str, interrupted: bool) -> Value {
    let usage = if text == "before" {
        json!({"input_tokens":5,"output_tokens":2,"total_tokens":7,"input_tokens_details":{"cached_tokens":2}})
    } else {
        json!({"input_tokens":7,"output_tokens":3,"total_tokens":10,"input_tokens_details":{"cached_tokens":4}})
    };
    let mut v = json!({"type":"response.completed","response":{"id":id,"status":"completed","output":[message(text)],"usage":usage}});
    if interrupted {
        v["type"] = json!("response.incomplete");
        v["response"]["status"] = json!("incomplete");
        v["response"]["incomplete_details"] = json!({"reason":"interrupted"});
    }
    v
}
async fn read(ws: &mut WebSocket) -> Value {
    let Some(Ok(Out::Text(text))) = ws.recv().await else {
        panic!("missing upstream frame");
    };
    serde_json::from_str(&text).unwrap()
}
async fn emit(ws: &mut WebSocket, v: Value) {
    ws.send(Out::Text(v.to_string().into())).await.unwrap();
}
fn texts(v: &Value) -> Vec<&str> {
    v["input"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["content"][0]["text"].as_str().unwrap())
        .collect()
}
pub(super) async fn upstream(mut ws: WebSocket, n: usize, barriers: Arc<Http>) {
    let v = read(&mut ws).await;
    assert_eq!(v["type"], "response.create");
    assert_eq!(v["model"], if n == 15 { "test-model" } else { LITE });
    if n == 11 {
        assert_eq!(
            texts(&v),
            ["start", "before", "new input", "after", "continue"]
        );
        assert!(v.get("previous_response_id").is_none());
        emit(&mut ws, end("next", "finished", false)).await;
        return;
    }
    let id = match n {
        10 => "public",
        13 => "stop",
        14 => "tool",
        15 => "standard",
        16 => "dropped",
        _ => unreachable!(),
    };
    emit(&mut ws, created(id)).await;
    if n == 15 {
        // Non-Lite WS must not send an interrupt even when the command is queued.
        barriers.ready.notified().await;
        emit(&mut ws, end(id, "before", false)).await;
    } else {
        let cmd = read(&mut ws).await;
        assert_eq!(
            cmd,
            json!({"type":"response.interrupt","response_id":id,"mode":"discard_partial_items"})
        );
        if n == 13 {
            emit(
                &mut ws,
                json!({"type":"response.interrupt.failed","response_id":id}),
            )
            .await;
            emit(
                &mut ws,
                json!({"type":"response.output_text.delta","output_index":0,"delta":"generating"}),
            )
            .await;
            barriers.ready.notified().await;
            emit(&mut ws, end(id, "before", false)).await;
            return;
        }
        if n == 14 {
            let mut terminal = end(id, "before", false);
            terminal["response"]["output"] = json!([{"type":"function_call","name":"lookup","call_id":"call_1","arguments":"{}","status":"completed"}]);
            emit(&mut ws, terminal).await;
            return;
        }
        let mut terminal = end(id, "before", true);
        if n == 10 {
            emit(&mut ws, json!({"type":"response.output_text.delta","output_index":1,"delta":"partial","sequence_number":1})).await;
            let mut partial = message("partial");
            partial["status"] = json!("incomplete");
            terminal["response"]["output"]
                .as_array_mut()
                .unwrap()
                .push(partial);
        }
        emit(&mut ws, terminal).await;
    }
    let next = read(&mut ws).await;
    assert_eq!(next["type"], "response.create");
    assert_eq!(next["previous_response_id"], id);
    assert_eq!(texts(&next), ["new input"]);
    assert_eq!(
        next["client_metadata"]["turn_id"],
        v["client_metadata"]["turn_id"]
    );
    if n == 16 {
        return;
    }
    // Late control ACK is not an ACK for the new sample.
    if n == 10 {
        emit(
            &mut ws,
            json!({"type":"response.interrupt.accepted","response_id":id}),
        )
        .await;
    }
    emit(&mut ws, created("internal")).await;
    emit(&mut ws,json!({"type":"response.output_item.done","output_index":0,"response_id":"internal","item":message("after")})).await;
    emit(&mut ws, end("internal", "after", false)).await;
}

#[derive(Default)]
pub(super) struct Http {
    active: AtomicBool,
    calls: AtomicUsize,
    ready: Arc<tokio::sync::Notify>,
}
impl Http {
    pub fn enabled(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }
    pub fn serve(&self, body: Bytes) -> Response {
        let v: Value =
            serde_json::from_slice(&zstd::stream::decode_all(&body[..]).unwrap()).unwrap();
        let count = self.calls.fetch_add(1, Ordering::SeqCst);
        let ready = self.ready.clone();
        let (id, text) = match count {
            0 => {
                assert_eq!(texts(&v), ["wait"]);
                ("http_1", "before")
            }
            1 => {
                assert_eq!(texts(&v), ["wait", "before", "first", "second"]);
                assert_eq!(v["input"][3]["content"][1]["image_url"], tests_media::FRAME);
                assert_eq!(v["input"][3]["content"][2]["audio_url"], tests_media::WAV);
                ("http_2", "after")
            }
            _ => panic!("duplicate HTTP attempt"),
        };
        let stream =
            futures_util::stream::iter([created(id), end(id, text, false)]).then(move |event| {
                let ready = ready.clone();
                async move {
                    if count == 0 && event["type"] == "response.completed" {
                        ready.notified().await;
                    }
                    Ok::<_, std::io::Error>(format!("data: {event}\n\n"))
                }
            });
        // Both the initial request and the continuation must read their SSE
        // bodies without relying on an accurate media type.
        let mut reply = Response::new(Body::from_stream(stream));
        if count == 1 {
            reply.headers_mut().insert(
                reqwest::header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
        }
        reply
    }
}

pub(super) async fn exercise(state: Arc<crate::admin::AdminState>, secret: &str, http: Arc<Http>) {
    use crate::network::{AccessPolicy, client_router};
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
        .insert("authorization", format!("Bearer {secret}").parse().unwrap());
    let (mut socket, _) = connect_async(req).await.unwrap();
    macro_rules! send {
        ($v:expr) => {
            socket
                .send(Message::Text($v.to_string().into()))
                .await
                .unwrap()
        };
    }
    macro_rules! recv {
        () => {{
            let msg = socket.next().await.unwrap().unwrap();
            serde_json::from_str::<Value>(msg.to_text().unwrap()).unwrap()
        }};
    }
    for id in ["public", "http_1", "stop", "tool", "standard", "dropped"] {
        let sse = id == "http_1";
        http.active.store(sse, Ordering::SeqCst);
        send!(
            json!({"type":"response.create","model":if sse || id=="standard" {"test-model"}else{LITE},"input":if sse{"wait"}else{"start"}})
        );
        let start = recv!();
        assert_eq!(start["response"]["id"], id, "{start}");
        if sse {
            send!(json!({"type":"response.steer","response_id":id,"input":"first"}));
            send!(
                json!({"type":"response.steer","response_id":id,"input":[{"role":"user","content":[{"type":"input_text","text":"second"},{"type":"input_image","image_url":tests_media::FRAME},{"type":"input_audio","audio_url":tests_media::WAV}]}]})
            );
            // The FIFO worker must finish both preceding additions before this rejection.
            send!(
                json!({"type":"response.steer","response_id":id,"input":[{"role":"developer","content":"rejected"}]})
            );
            let rejected = recv!();
            assert_eq!(rejected["type"], "error", "{rejected}");
            http.ready.notify_one();
        } else {
            send!(json!({"type":"response.steer","response_id":"other","input":"wrong"}));
            assert_eq!(recv!()["type"], "error");
            send!(json!({"type":"response.steer","response_id":42,"input":"invalid"}));
            assert_eq!(recv!()["type"], "error");
            send!(json!({"type":"response.steer","response_id":id,"input":"new input"}));
        }
        if id == "public" {
            assert_eq!(recv!()["delta"], "partial");
            let discard = recv!();
            assert_eq!(
                discard["type"], "response.steer.discard_partial_items",
                "{discard}"
            );
            assert_eq!(discard["from_output_index"], 1);
            assert_eq!(discard["sequence_number"], 2);
        }
        if id == "standard" {
            send!(
                json!({"type":"response.steer","response_id":id,"input":[{"role":"developer","content":"barrier"}]})
            );
            assert_eq!(recv!()["type"], "error");
            http.ready.notify_one();
        }
        if id == "stop" {
            assert_eq!(recv!()["delta"], "generating");
            send!(
                json!({"type":"response.interrupt","response_id":id,"mode":"discard_partial_items"})
            );
            assert_eq!(recv!()["type"], "response.interrupt.failed");
            http.ready.notify_one();
        }
        if matches!(id, "tool" | "stop") {
            let rejected = recv!();
            assert_eq!(rejected["type"], "response.steer.failed", "{rejected}");
            assert_eq!(rejected["response_id"], id);
            let terminal = recv!();
            assert_eq!(terminal["type"], "response.completed", "{terminal}");
            assert_eq!(terminal["response"]["usage"]["total_tokens"], 7);
            if id == "tool" {
                assert_eq!(terminal["response"]["output"][0]["call_id"], "call_1");
            }
            continue;
        }
        if id == "dropped" {
            assert_eq!(recv!()["type"], "error");
            break;
        }
        if !sse {
            let done = recv!();
            assert_eq!(done["type"], "response.output_item.done", "{done}");
            assert_eq!(done["output_index"], 1);
            assert_eq!(done["response_id"], id);
            if id == "public" {
                assert_eq!(done["sequence_number"], 3);
            }
        }
        let v = recv!();
        assert_eq!(v["type"], "response.completed", "{v}");
        let r = &v["response"];
        assert_eq!(r["id"], id);
        assert_eq!(r["output"], json!([message("before"), message("after")]));
        assert_eq!(r["usage"]["total_tokens"], 17);
        assert_eq!(r["usage"]["input_tokens_details"]["cached_tokens"], 6);
        if id == "public" {
            send!(
                json!({"type":"response.create","model":LITE,"previous_response_id":id,"input":"continue"})
            );
            let next = recv!();
            assert_eq!(next["response"]["id"], "next", "{next}");
        }
    }
    assert_eq!(http.calls.load(Ordering::SeqCst), 2);
    socket.close(None).await.unwrap();
    task.abort();
}

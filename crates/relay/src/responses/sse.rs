//! HTTP framing for native Responses. Heartbeats never enter the model or usage stream.
use super::{CancelOnDrop, Duration, Value, json, mpsc};
use axum::response::{IntoResponse, Response, Sse, sse::Event};
use std::convert::Infallible;

const IDLE: Duration = Duration::from_secs(15);

#[derive(Default)]
struct Progress {
    response: Option<Value>,
    sequence: u64,
    ended: bool,
}

impl Progress {
    async fn next(&mut self, rx: &mut mpsc::Receiver<Value>) -> Option<Event> {
        if self.ended {
            return None;
        }
        let mut event = match tokio::time::timeout(IDLE, rx.recv()).await {
            Ok(Some(value)) => value,
            Ok(None) => {
                // The producer may have lost the final bounded send. Plain EOF
                // leaves the client guessing whether a tool turn succeeded.
                let error = super::missing_terminal();
                if let Some(mut response) = self.response.take() {
                    response["status"] = json!("failed");
                    response["error"] = json!(error);
                    json!({"type":"response.failed","response":response})
                } else {
                    json!({"type":"error","code":error.code,"message":error.message,"param":null})
                }
            }
            // Codex only resets its idle timer on data events. Before the first
            // response ID we can keep the connection open but cannot invent one.
            Err(_) => match &self.response {
                Some(response) => json!({"type":"response.in_progress","response":response}),
                None => return Some(Event::default().comment("")),
            },
        };
        match event["type"].as_str() {
            Some("response.created" | "response.in_progress") if self.response.is_none() => {
                let r = &event["response"];
                if r["id"].as_str().is_some_and(|id| !id.is_empty()) {
                    // Do not retain or repeat large instructions, tools or generated items.
                    self.response = Some(json!({
                        "id":r["id"], "object":"response", "status":"in_progress",
                        "created_at":r["created_at"], "model":r["model"], "output":[],
                        "error":null, "usage":null, "store":false
                    }));
                }
            }
            Some(
                "response.completed"
                | "response.failed"
                | "response.incomplete"
                | "response.cancelled"
                | "error",
            ) => self.ended = true,
            _ => {}
        }
        // Sequence numbers describe the actual HTTP wire, including idle events.
        event["sequence_number"] = self.sequence.into();
        self.sequence += 1;
        Some(
            Event::default()
                .event(event["type"].as_str().unwrap_or("error"))
                .data(event.to_string()),
        )
    }
}

pub(super) fn response(rx: mpsc::Receiver<Value>, guard: CancelOnDrop) -> Response {
    let stream = futures_util::stream::unfold(
        (rx, guard, Progress::default()),
        |(mut rx, guard, mut progress)| async move {
            let event = progress.next(&mut rx).await?;
            Some((Ok::<_, Infallible>(event), (rx, guard, progress)))
        },
    );
    Sse::new(stream).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use tokio_util::sync::CancellationToken;

    fn data(frame: &[u8]) -> Value {
        let text = std::str::from_utf8(frame).unwrap();
        let line = text
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .unwrap();
        serde_json::from_str(line).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn silent_stream_keeps_one_response_and_numbers_real_and_idle_events() {
        let (tx, rx) = mpsc::channel(8);
        let cancel = CancellationToken::new();
        let mut stream = response(rx, CancelOnDrop(cancel.clone()))
            .into_body()
            .into_data_stream();
        assert!(stream.next().await.unwrap().unwrap().starts_with(b":"));
        tx.send(json!({"type":"response.created","sequence_number":0,"response":{
            "id":"resp_test", "model":"m", "created_at":123,"instructions":"private", "tools":["private"]}})).await.unwrap();
        let first = data(&stream.next().await.unwrap().unwrap());
        assert_eq!(first["sequence_number"], 0);
        tx.send(json!({"type":"response.output_text.delta","delta":"hello","sequence_number":1}))
            .await
            .unwrap();
        assert_eq!(
            data(&stream.next().await.unwrap().unwrap())["delta"],
            "hello"
        );
        let start = tokio::time::Instant::now();
        for seq in 2..=3 {
            let frame = stream.next().await.unwrap().unwrap();
            let event = data(&frame);
            assert_eq!(event["sequence_number"], seq);
            assert_eq!(event["type"], "response.in_progress");
            assert_eq!(event["response"]["id"], "resp_test");
            assert_eq!(event["response"]["model"], "m");
            assert_eq!(event["response"]["status"], "in_progress");
            assert!(!event.to_string().contains("private"));
        }
        assert_eq!(start.elapsed(), IDLE * 2);
        tx.send(
            json!({"type":"response.completed","sequence_number":2,"response":{"id":"resp_test"}}),
        )
        .await
        .unwrap();
        drop(tx);
        let end = data(&stream.next().await.unwrap().unwrap());
        assert_eq!(end["sequence_number"], 4);
        assert_eq!(end["type"], "response.completed");
        assert!(stream.next().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn premature_producer_close_emits_one_terminal_and_keeps_the_response_id() {
        for started in [false, true] {
            let (tx, rx) = mpsc::channel(2);
            if started {
                tx.send(
                    json!({"type":"response.created","response":{"id":"resp_tool","model":"m"}}),
                )
                .await
                .unwrap();
            }
            drop(tx);
            let mut stream = response(rx, CancelOnDrop(CancellationToken::new()))
                .into_body()
                .into_data_stream();
            if started {
                assert_eq!(
                    data(&stream.next().await.unwrap().unwrap())["type"],
                    "response.created"
                );
            }
            let end = data(&stream.next().await.unwrap().unwrap());
            assert_eq!(end["sequence_number"], u64::from(started));
            if started {
                assert_eq!(end["type"], "response.failed");
                assert_eq!(end["response"]["id"], "resp_tool");
                assert_eq!(end["response"]["status"], "failed");
                assert_eq!(
                    end["response"]["error"]["code"],
                    "UPSTREAM_INVALID_RESPONSE"
                );
            } else {
                assert_eq!(end["type"], "error");
                assert_eq!(end["code"], "UPSTREAM_INVALID_RESPONSE");
            }
            assert!(stream.next().await.is_none());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn disconnect_while_waiting_cancels_without_an_extra_task() {
        let (tx, rx) = mpsc::channel(1);
        let cancel = CancellationToken::new();
        let mut stream = response(rx, CancelOnDrop(cancel.clone()))
            .into_body()
            .into_data_stream();
        tx.send(json!({"type":"response.created","response":{"id":"r"}}))
            .await
            .unwrap();
        stream.next().await.unwrap().unwrap();
        assert!(futures_util::poll!(stream.next()).is_pending());
        drop(stream);
        assert!(cancel.is_cancelled());
        assert!(tx.is_closed());
    }
}

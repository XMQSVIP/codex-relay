//! Optional, lossy evidence from a local app-server. A trace is never an RPC,
//! a reason to extend an idle deadline or evidence of a particular tool's input.
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    process::Stdio,
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader},
    process::{ChildStderr, Command},
};
use uuid::Uuid;

// Do not enable codex_api::sse::responses=trace globally. That target also
// emits the full SSE payload outside this WebSocket span. Never forward stderr.
pub(crate) fn configure(command: &mut Command) {
    command.stderr(Stdio::piped()).env("LOG_FORMAT", "json").env(
        "RUST_LOG",
        "off,codex_api::endpoint::responses_websocket[responses_websocket.stream_request]=trace,codex_core::session::turn_input=trace",
    );
}

const MAX_LINE: u64 = 8192;
type Key = (Uuid, Uuid);

#[derive(Clone, Default)]
pub(crate) struct Monitor(Arc<Mutex<HashMap<Key, Counts>>>);

#[derive(Default, Clone, Copy)]
struct Counts {
    start_ms: u64,
    request_seen: bool,
    deltas: u64,
    first_delta: Option<u64>,
    last_delta: Option<u64>,
    done: u64,
    last_done: Option<u64>,
}

pub(crate) struct Watch<'a> {
    monitor: &'a Monitor,
    key: Key,
    request: Uuid,
}

impl Drop for Watch<'_> {
    fn drop(&mut self) {
        self.monitor.0.lock().unwrap().remove(&self.key);
    }
}

impl Watch<'_> {
    pub(crate) fn report_timeout(&self) {
        let counts = self.monitor.0.lock().unwrap()[&self.key];
        crate::service_log::event!("{}", counts.record(self.request, crate::now_ms()));
    }
}

impl Counts {
    fn record(self, request: Uuid, now: u64) -> Value {
        let age = |time: u64| now.checked_sub(time);
        // A missing span, unsupported app-server or SSE fallback must not be
        // reported as a WebSocket request that returned zero deltas.
        let observed = self.request_seen || self.deltas != 0 || self.done != 0;
        json!({
            "event":"native_ws_tool_progress", "requestId":request,
            "wsRequestSeen":self.request_seen, "deltaCount":observed.then_some(self.deltas),
            "firstDeltaAgoMs":self.first_delta.and_then(age), "lastDeltaAgoMs":self.last_delta.and_then(age),
            "argumentsDoneCount":observed.then_some(self.done), "lastArgumentsDoneAgoMs":self.last_done.and_then(age)
        })
    }
}

impl Monitor {
    pub(crate) fn start(stderr: ChildStderr) -> Self {
        let monitor = Self::default();
        tokio::spawn(monitor.clone().drain(stderr));
        monitor
    }

    pub(crate) fn watch(
        &self,
        thread: &str,
        turn: &str,
        start_ms: u64,
        request: Uuid,
    ) -> Option<Watch<'_>> {
        let key = (thread.parse().ok()?, turn.parse().ok()?);
        let mut active = self.0.lock().unwrap();
        let std::collections::hash_map::Entry::Vacant(slot) = active.entry(key) else {
            return None;
        };
        slot.insert(Counts {
            start_ms,
            ..Counts::default()
        });
        Some(Watch {
            monitor: self,
            key,
            request,
        })
    }

    async fn drain(self, stderr: impl AsyncRead + Unpin) {
        let mut reader = BufReader::new(stderr);
        let mut line = Vec::new();
        let mut skipping = false;
        loop {
            line.clear();
            match (&mut reader)
                .take(MAX_LINE)
                .read_until(b'\n', &mut line)
                .await
            {
                Ok(0) | Err(_) => return,
                Ok(_) if line.ends_with(b"\n") => {
                    if !skipping {
                        self.observe(&line);
                    }
                    skipping = false;
                }
                // Discard the entire oversized line, including JSON-looking suffixes.
                _ => skipping = true,
            }
        }
    }

    fn observe(&self, line: &[u8]) {
        let Ok(event) = serde_json::from_slice::<Value>(line) else {
            return;
        };
        let span = &event["span"];
        if span["name"] != "responses_websocket.stream_request"
            || span["transport"] != "responses_websocket"
        {
            return;
        }
        let Some(spans) = event["spans"].as_array() else {
            return;
        };
        let mut parents = spans.iter().filter(|s| s["name"] == "codex.turn_input");
        let Some(parent) = parents.next() else { return };
        if parents.next().is_some() {
            return;
        }
        let id = |s: &Value| s.as_str()?.parse::<Uuid>().ok();
        let (Some(thread), Some(turn), Some(ts)) = (
            id(&parent["conversation.id"]),
            id(&parent["turn.id"]),
            event["timestamp"]
                .as_str()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .and_then(|d| u64::try_from(d.timestamp_millis()).ok()),
        ) else {
            return;
        };
        let mut active = self.0.lock().unwrap();
        let Some(c) = active.get_mut(&(thread, turn)) else {
            return;
        };
        // A live callback may resume the same native turn in the next request.
        if ts < c.start_ms {
            return;
        }
        let fields = &event["fields"];
        if event["target"] == "codex_otel.trace_safe"
            && fields["event.name"] == "codex.websocket_request"
        {
            c.request_seen = true;
        } else if event["target"] == "codex_api::sse::responses" && event["level"] == "TRACE" {
            match fields["message"].as_str() {
                Some("unhandled responses event: response.function_call_arguments.delta") => {
                    c.deltas += 1;
                    c.first_delta.get_or_insert(ts);
                    c.last_delta = Some(ts);
                }
                Some("unhandled responses event: response.function_call_arguments.done") => {
                    c.done += 1;
                    c.last_done = Some(ts);
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests;

//! A submission has one budget through upload, headers and first useful data.
//! Only explicit model activity can open a longer silent interval.
use crate::error::{Error, Result};
use serde_json::Value;
use std::time::Duration;
use tokio::time::Instant;

#[derive(Clone, Copy)]
enum Phase {
    Output,
    Reasoning,
    Tool,
}

impl Phase {
    fn limit(self) -> Duration {
        match self {
            Self::Output => Progress::OUTPUT_IDLE,
            Self::Reasoning => Duration::from_secs(1200),
            Self::Tool => Duration::from_secs(600),
        }
    }

    fn item(item: &Value, done: bool) -> Self {
        match item["type"].as_str() {
            Some("reasoning") => Self::Reasoning,
            Some("message")
                if done
                    && item["role"] == "assistant"
                    && (item["status"].is_null() || item["status"] == "completed")
                    && matches!(
                        item["phase"].as_str(),
                        Some("commentary" | "partial_answer")
                    )
                    && item["content"].as_array().is_some_and(|parts| {
                        parts
                            .iter()
                            .any(|p| p["type"] == "output_text" && nonempty(&p["text"]))
                    }) =>
            {
                Self::Reasoning
            }
            Some(kind) if !done && kind.ends_with("_call") => Self::Tool,
            _ => Self::Output,
        }
    }
}

fn nonempty(value: &Value) -> bool {
    value.as_str().is_some_and(|v| !v.is_empty())
}

pub(crate) struct Progress {
    pub(crate) deadline: Instant,
    received: bool,
    phase: Phase,
    // Only advance once per item boundary. Never keep the conversation here.
    added: Option<u64>,
    content_done: Option<(u64, u64)>,
    finished: Option<u64>,
    unindexed: Option<(String, bool)>,
}
impl Progress {
    pub(crate) const OUTPUT_IDLE: Duration = Duration::from_secs(300);

    pub(crate) fn new() -> Self {
        Self {
            deadline: Instant::now() + Phase::Output.limit(),
            received: false,
            phase: Phase::Output,
            added: None,
            content_done: None,
            finished: None,
            unindexed: None,
        }
    }
    pub(crate) fn timeout(&self) -> Error {
        Error::new(
            "UPSTREAM_TIMEOUT",
            if !self.received {
                "提交后 300 秒内未收到上游有效响应，未重发请求。"
            } else {
                match self.phase {
                    Phase::Output => "上游连续 300 秒没有有效响应进展，未重发请求。",
                    Phase::Reasoning => {
                        "等待推理后续输出时，上游连续 1200 秒没有有效进展，未重发请求。"
                    }
                    Phase::Tool => "等待上游工具调用时，连续 600 秒没有有效进展，未重发请求。",
                }
            },
        )
    }
    pub(crate) async fn wait<F: std::future::Future>(&self, work: F) -> Result<F::Output> {
        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(self.deadline) => Err(self.timeout()),
            value = work => Ok(value),
        }
    }
    fn advance(&mut self, phase: Phase) {
        self.phase = phase;
        self.deadline = Instant::now() + phase.limit();
        self.received = true;
    }
    pub(super) fn data(&mut self, chunk: &[u8]) {
        // Some non-streaming providers send whitespace until the JSON is ready.
        if !chunk.trim_ascii_start().is_empty() {
            self.advance(Phase::Output);
        }
    }
    fn new_item_boundary(&mut self, event: &Value, done: bool) -> bool {
        // Some upstreams omit output_index. Track only the most recent
        // bounded item ID so successive tools do not all look like item 0.
        let index = event["output_index"].as_u64();
        if index.is_none()
            && let Some(id) = event["item"]["id"]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 512)
        {
            if let Some((last, finished)) = &self.unindexed
                && last == id
                && (!done || *finished)
            {
                return false;
            }
            self.unindexed = Some((id.to_owned(), done));
            return true;
        }
        let index = index.unwrap_or(0);
        if self.finished.is_some_and(|i| i >= index)
            || (!done && self.added.is_some_and(|i| i >= index))
        {
            return false;
        }
        if done {
            self.finished = Some(index);
        } else {
            self.added = Some(index);
        }
        true
    }
    pub(crate) fn event(&mut self, event: &Value) {
        let Some(kind) = event["type"].as_str() else {
            return;
        };
        let phase = match kind {
            "response.created" if !self.received => Phase::Output,
            "response.output_item.added" | "response.output_item.done" => {
                let item = &event["item"];
                let done = kind == "response.output_item.done";
                if !nonempty(&item["type"]) || !self.new_item_boundary(event, done) {
                    return;
                }
                Phase::item(item, done)
            }
            "response.output_text.done"
            | "response.refusal.done"
            | "response.reasoning_text.done"
            | "response.reasoning_summary_text.done"
            | "response.function_call_arguments.done"
            | "response.custom_tool_call_input.done" => {
                let position = (
                    event["output_index"].as_u64().unwrap_or(0),
                    event["content_index"]
                        .as_u64()
                        .or_else(|| event["summary_index"].as_u64())
                        .unwrap_or(0),
                );
                if self.finished.is_some_and(|i| i >= position.0)
                    || self.content_done.is_some_and(|p| p >= position)
                    || !["text", "refusal", "arguments", "input"]
                        .iter()
                        .any(|k| nonempty(&event[*k]))
                {
                    return;
                }
                self.content_done = Some(position);
                if kind.starts_with("response.reasoning_") {
                    Phase::Reasoning
                } else {
                    Phase::Output
                }
            }
            "response.reasoning_text.delta" | "response.reasoning_summary_text.delta"
                if nonempty(&event["delta"]) =>
            {
                Phase::Reasoning
            }
            "response.function_call_arguments.delta"
            | "response.custom_tool_call_input.delta"
            | "response.mcp_call_arguments.delta"
            | "response.code_interpreter_call_code.delta"
                if nonempty(&event["delta"]) =>
            {
                Phase::Tool
            }
            "response.output_text.delta"
            | "response.refusal.delta"
            | "response.audio.delta"
            | "response.audio_transcript.delta"
                if nonempty(&event["delta"]) =>
            {
                Phase::Output
            }
            "response.image_generation_call.partial_image"
                if nonempty(&event["partial_image_b64"]) =>
            {
                Phase::Tool
            }
            "response.completed"
            | "response.failed"
            | "response.incomplete"
            | "response.cancelled"
            | "error" => Phase::Output,
            // Preserve progress for the standalone image routes.
            "image_generation.partial_image"
            | "image_edit.partial_image"
            | "image_generation.completed"
            | "image_edit.completed" => Phase::Output,
            _ => return,
        };
        self.advance(phase);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test(start_paused = true)]
    async fn json_keepalives_cannot_extend_the_first_or_next_body_deadline() {
        let mut progress = Progress::new();
        let first = progress.deadline;
        tokio::time::advance(Duration::from_secs(200)).await;
        progress.data(b" \r\n\t");
        assert_eq!(progress.deadline, first);
        progress.data(br#" {"id":"response","#);
        let next = first + Duration::from_secs(200);
        assert_eq!(progress.deadline, next);
        tokio::time::advance(Duration::from_secs(200)).await;
        progress.data(b"\n");
        assert_eq!(progress.deadline, next);
    }

    #[tokio::test(start_paused = true)]
    async fn separate_unindexed_items_count_once_without_recording_tool_payloads() {
        let mut p = Progress::new();
        for (id, kind, limit) in [("first", "message", 300), ("second", "reasoning", 1200)] {
            let event = json!({"type":"response.output_item.added","item":{"id":id,"type":kind}});
            p.event(&event);
            let expected = Instant::now() + Duration::from_secs(limit);
            tokio::time::advance(Duration::from_secs(60)).await;
            p.event(&event);
            assert_eq!(p.deadline, expected);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn silent_reasoning_and_tool_work_have_separate_bounded_windows() {
        for (item, limit) in [
            (json!({"type":"reasoning"}), 1200),
            (json!({"type":"function_call"}), 600),
            (json!({"type":"web_search_call"}), 600),
            (json!({"type":"image_generation_call"}), 600),
            (json!({"type":"message"}), 300),
        ] {
            let mut progress = Progress::new();
            let event = json!({"type":"response.output_item.added","output_index":1,"item":item});
            progress.event(&event);
            let end = Instant::now() + Duration::from_secs(limit);
            assert_eq!(progress.deadline, end);
            tokio::time::advance(Duration::from_secs(limit - 1)).await;
            for noise in [
                event,
                json!({"type":"response.created"}),
                json!({"type":"response.in_progress"}),
                json!({"type":"response.reasoning_text.delta","delta":""}),
                json!({"type":"response.function_call_arguments.delta","delta":{}}),
                json!({"type":"response.metadata.delta","delta":"keepalive"}),
                json!({"type":"response.metadata.done"}),
            ] {
                progress.event(&noise);
                assert_eq!(progress.deadline, end);
            }
            let err = progress
                .wait(std::future::pending::<()>())
                .await
                .unwrap_err();
            assert_eq!(err.code, "UPSTREAM_TIMEOUT");
            assert_eq!(Instant::now(), end);
            assert!(err.message.contains(&limit.to_string()));
            progress.event(&json!({"type":"response.output_text.delta","delta":"answer"}));
            assert_eq!(progress.deadline, end + Duration::from_secs(300));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn real_deltas_renew_their_phase_and_repeated_item_done_does_not() {
        let mut p = Progress::new();
        for (kind, secs) in [
            ("response.reasoning_summary_text.delta", 1200),
            ("response.custom_tool_call_input.delta", 600),
            ("response.output_text.delta", 300),
        ] {
            for _ in 0..2 {
                tokio::time::advance(Duration::from_secs(90)).await;
                p.event(&json!({"type":kind,"delta":"x"}));
                assert_eq!(p.deadline, Instant::now() + Duration::from_secs(secs));
            }
        }
        let done = json!({"type":"response.output_item.done","output_index":0,
            "item":{"type":"message","phase":"commentary","role":"assistant",
            "content":[{"type":"output_text","text":"working"}]}});
        p.event(&done);
        let end = Instant::now() + Duration::from_secs(1200);
        tokio::time::advance(Duration::from_secs(200)).await;
        p.event(&done);
        assert_eq!(p.deadline, end);
        p.event(&json!({"type":"response.output_item.done","output_index":1,
            "item":{"type":"function_call","arguments":"{}"}}));
        assert_eq!(p.deadline, Instant::now() + Duration::from_secs(300));
    }
}

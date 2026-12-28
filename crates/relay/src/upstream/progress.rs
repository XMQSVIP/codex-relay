//! A submission has one budget through upload, headers and first useful data.
//! After that, only model events (or non-SSE body bytes) restart the idle timer.
use crate::error::{Error, Result};
use serde_json::Value;
use std::time::Duration;
use tokio::time::Instant;

const IDLE: Duration = Duration::from_secs(300);

pub(crate) struct Progress {
    pub(crate) deadline: Instant,
    received: bool,
}
impl Progress {
    pub(crate) fn new() -> Self {
        Self {
            deadline: Instant::now() + IDLE,
            received: false,
        }
    }
    pub(crate) fn timeout(&self) -> Error {
        Error::new(
            "UPSTREAM_TIMEOUT",
            if self.received {
                "上游连续 300 秒没有有效响应进展，未重发请求。"
            } else {
                "提交后 300 秒内未收到上游有效响应，未重发请求。"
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
    pub(super) fn data(&mut self) {
        self.deadline = Instant::now() + IDLE;
        self.received = true;
    }
    pub(crate) fn event(&mut self, event: &Value) {
        let Some(kind) = event["type"].as_str() else {
            return;
        };
        let progress = match kind {
            "response.created" => !self.received,
            "response.metadata" | "response.in_progress" | "response.queued" => false,
            k if k.ends_with(".delta") => !event["delta"].is_null() && event["delta"] != "",
            k => {
                k.ends_with(".added")
                    || k.ends_with(".done")
                    || k.ends_with(".completed")
                    || matches!(
                        k,
                        "error"
                            | "response.failed"
                            | "response.incomplete"
                            | "response.cancelled"
                            | "response.image_generation_call.partial_image"
                            | "image_generation.partial_image"
                            | "image_edit.partial_image"
                    )
            }
        };
        if progress {
            self.data();
        }
    }
}

//! An isolated transfer: no response bindings, pooled sockets or content journal.
use super::{Config, Connections, bindings::Binding, dispatch::Events, transport};
use crate::{
    error::{Error, Result},
    operations::ClientAccess,
    streaming::StreamSummary,
};
use axum::http::{HeaderMap, Method, header};
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

pub(crate) async fn run(
    config: Config,
    proxy: crate::app_server_proxy::ResolvedProxy,
    id: Uuid,
    model: String,
    reasoning_effort: Option<String>,
    history: Vec<Value>,
    outgoing: mpsc::Sender<Value>,
) -> Result<StreamSummary> {
    let mut value = json!({"model":model,"input":history,"stream":true,"store":false,"tools":[],"tool_choice":"none"});
    if let Some(effort) = reasoning_effort {
        value["reasoning"] = json!({"effort":effort});
    }
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    let binding = Binding {
        pending_request: None,
        native_tools: false,
        search_options: None,
        account: id,
        model: model.clone(),
        provider: config.provider(),
        websocket: false,
    };
    // This scope owns its connection and never remembers response IDs.
    let access = ClientAccess {
        alternatives: vec![],
        group_models: vec![],
        denied_models: vec![],
        fast_mode: false,
        key_id: Uuid::new_v4(),
        group_id: Uuid::nil(),
        models: vec![],
    };
    let connections = Connections::default();
    let mut transfer = transport::send(
        &config,
        &connections.client(id, &binding.provider, &proxy).await?,
        || proxy.client(),
        Method::POST,
        "responses",
        None,
        &headers,
        super::passthrough::Payload::Json(0),
        value,
        &binding,
        None,
        &access,
        &connections,
        || Ok(()),
    )
    .await?;
    if !transfer.status.is_success() {
        return Err(transport::status_error(transfer.status));
    }
    let sse = transfer
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| crate::http_media::is_type(s, "text/event-stream"));
    outgoing
        .send(json!({"type":"test.ready","model":model}))
        .await
        .map_err(|_| closed())?;
    let mut text = ChatText::default();
    let mut events = Events::default();
    let mut document = Vec::new();
    while let Some(chunk) = transfer.chunks.next().await {
        let chunk = chunk?;
        if !sse {
            if document.len().saturating_add(chunk.len()) > 64 * 1024 * 1024 {
                return Err(Error::new("OUTPUT_LIMIT", "测试响应超过 64 MiB。"));
            }
            document.extend_from_slice(&chunk);
            continue;
        }
        for event in events.push(&chunk)? {
            match event["type"].as_str() {
                Some("response.output_text.delta" | "response.output_text.done") => {
                    let done = event["type"] == "response.output_text.done";
                    let part = (
                        event["output_index"].as_u64().unwrap_or(0),
                        event["content_index"].as_u64().unwrap_or(0),
                    );
                    if let Some(value) = event[if done { "text" } else { "delta" }].as_str() {
                        text.push(&outgoing, part, value, done).await?;
                    }
                }
                Some("response.completed") => {
                    return text
                        .finish(&outgoing, &event["response"], transfer.model_started_at)
                        .await;
                }
                Some(
                    "response.failed" | "response.incomplete" | "response.cancelled" | "error",
                ) => {
                    return Err(Error::new(
                        "UPSTREAM_REQUEST_FAILED",
                        "上游未能完成测试回复。",
                    ));
                }
                _ => {}
            }
        }
    }
    if !sse {
        let response = super::dispatch::parse_document(&document)?;
        if super::dispatch::json_response_event_type(&response, false)? == "response.completed" {
            return text
                .finish(&outgoing, &response, transfer.model_started_at)
                .await;
        }
        return Err(Error::new(
            "UPSTREAM_REQUEST_FAILED",
            "上游未能完成测试回复。",
        ));
    }
    Err(Error::new(
        "UPSTREAM_INVALID_RESPONSE",
        "上游流提前断开，未收到完成事件。",
    ))
}

#[derive(Default)]
struct ChatText {
    parts: std::collections::BTreeMap<(u64, u64), String>,
    bytes: usize,
    first: Option<u64>,
}
impl ChatText {
    async fn push(
        &mut self,
        tx: &mpsc::Sender<Value>,
        part: (u64, u64),
        text: &str,
        complete: bool,
    ) -> Result<()> {
        let suffix = if complete {
            let prefix = self.parts.get(&part).map_or("", String::as_str);
            text.strip_prefix(prefix).ok_or_else(|| {
                Error::new("UPSTREAM_INVALID_RESPONSE", "测试回复终态与增量不一致。")
            })?
        } else {
            text
        };
        if suffix.is_empty() {
            return Ok(());
        }
        self.bytes = self.bytes.saturating_add(suffix.len());
        if self.bytes > 1024 * 1024 {
            return Err(Error::new("OUTPUT_LIMIT", "测试回复超过 1 MiB，已停止。"));
        }
        self.parts.entry(part).or_default().push_str(suffix);
        self.first.get_or_insert_with(crate::now_ms);
        // The admin stream can only append. A missing prefix of any earlier
        // part can still arrive in response.completed, even after later deltas.
        if part == (0, 0) {
            Self::emit(tx, suffix).await?;
        }
        Ok(())
    }
    async fn emit(tx: &mpsc::Sender<Value>, text: &str) -> Result<()> {
        tx.send(json!({"type":"response.output_text.delta","delta":text}))
            .await
            .map_err(|_| closed())
    }
    async fn finish(
        mut self,
        tx: &mpsc::Sender<Value>,
        response: &Value,
        started: Option<u64>,
    ) -> Result<StreamSummary> {
        for (i, item) in response["output"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            if item["type"] != "message"
                || item["role"]
                    .as_str()
                    .is_some_and(|role| role != "assistant")
            {
                continue;
            }
            for (j, part) in item["content"].as_array().into_iter().flatten().enumerate() {
                if part["type"] == "output_text"
                    && let Some(text) = part["text"].as_str()
                {
                    self.push(tx, (i as u64, j as u64), text, true).await?;
                }
            }
        }
        for (part, text) in self.parts {
            if part != (0, 0) {
                Self::emit(tx, &text).await?;
            }
        }
        let mut summary = super::summary(response, self.first);
        summary.model_started_at = started;
        Ok(summary)
    }
}
fn closed() -> Error {
    Error::new("STREAM_CONSUMER_CLOSED", "测试窗口已关闭。")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn deferred_parts_share_the_output_budget_and_preserve_live_first_deltas() {
        let (tx, mut rx) = mpsc::channel(2);
        let mut text = ChatText::default();
        text.push(&tx, (0, 0), "A", false).await.unwrap();
        assert_eq!(rx.try_recv().unwrap()["delta"], "A");
        let second = "b".repeat(1024 * 1024 - 1);
        text.push(&tx, (0, 1), &second, false).await.unwrap();
        text.push(&tx, (0, 1), &second, true).await.unwrap();
        assert!(rx.try_recv().is_err());
        assert_eq!(
            text.push(&tx, (0, 0), "AB", true).await.unwrap_err().code,
            "OUTPUT_LIMIT"
        );
    }
}

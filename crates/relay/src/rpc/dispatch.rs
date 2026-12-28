use super::Rpc;
use crate::error::{Error, Result};
use serde_json::Value;

#[derive(serde::Deserialize)]
pub(super) struct EchoHeader {
    method: String,
    params: Params,
    #[serde(default, deserialize_with = "present")]
    id: bool,
}

fn present<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<bool, D::Error> {
    serde::Deserialize::deserialize(d).map(|_: serde::de::IgnoredAny| true)
}

#[derive(serde::Deserialize)]
struct Params {
    #[serde(rename = "turnId")]
    turn_id: String,
}

impl EchoHeader {
    pub(super) fn is_input_echo(&self) -> bool {
        !self.id && input_echo(&self.method, &self.params.turn_id)
    }
}

fn input_echo(method: &str, turn: &str) -> bool {
    method == "rawResponseItem/completed" && turn.starts_with("auto-compact-")
}

impl Rpc {
    pub(super) fn receive(&self, text: &str) -> Result<()> {
        if text.len() > self.inner.max_bytes {
            return Err(Error::new("RPC_SIZE", "原生消息超限。"));
        }
        // Ignore only synthetic input echoes, never responses or callbacks.
        // Serde skips the unneeded item payload without allocating its strings.
        if text.len() > super::MAX_BYTES
            && serde_json::from_str(text)
                .as_ref()
                .is_ok_and(EchoHeader::is_input_echo)
        {
            return Ok(());
        }
        let mut message: Value = serde_json::from_str(text)?;
        if !message.is_object() {
            return Err(Error::new("RPC_PROTOCOL", "原生消息无效。"));
        }
        if self.handle_host_callback(&message)? {
            return Ok(());
        }
        if let Some(method) = message["method"].as_str() {
            if let Some(id) = message.get("id") {
                if !id.is_string() && !id.is_number() {
                    return Err(Error::new("RPC_PROTOCOL", "原生消息标识无效。"));
                }
                if self.handle_auth_refresh(id, &message)? {
                    return Ok(());
                }
                if self.handle_tool_callback(id, &message)? {
                    return Ok(());
                }
                self.reject_client_callback(id, method, &message["params"]["threadId"])?;
            } else if input_echo(
                method,
                message["params"]["turnId"].as_str().unwrap_or_default(),
            ) {
                let p = &message["params"];
                if matches!(
                    p["item"]["type"].as_str(),
                    Some(
                        "additional_tools"
                            | "function_call"
                            | "function_call_output"
                            | "message"
                            | "compaction"
                    )
                ) && let Some(thread) = p["threadId"].as_str()
                    && let Some(channel) = self.inner.thread_events.lock().unwrap().get(thread)
                {
                    channel.injected_item(&p["item"], p["turnId"].as_str().unwrap_or_default());
                }
            } else {
                // A long history can echo thousands of items before turn/start
                // returns. Only live events belong in the collector's backlog.
                self.publish_sized(message, text.len());
            }
            return Ok(());
        }
        self.handle_response(&mut message)
    }

    fn handle_response(&self, message: &mut Value) -> Result<()> {
        let id = message
            .get("id")
            .filter(|v| v.is_string() || v.is_number())
            .ok_or_else(|| Error::new("RPC_PROTOCOL", "原生响应缺少标识。"))?;
        if message.get("result").is_some() == message.get("error").is_some() {
            return Err(Error::new("RPC_PROTOCOL", "原生响应格式无效。"));
        }
        let key = id
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| id.to_string());
        if let Some(sender) = self.inner.pending.lock().unwrap().remove(&key) {
            let result = if message.get("error").is_some() {
                Err(super::remote_error::from_value(&message["error"]))
            } else {
                Ok(message["result"].take())
            };
            let _ = sender.send(result);
        }
        Ok(())
    }
}

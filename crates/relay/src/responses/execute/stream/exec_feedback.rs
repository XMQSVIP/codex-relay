//! A rejected dynamic-tool envelope is an adapter failure, not a client call.
//! Correlate both native event streams before reporting it on the same turn.
use super::{CancellationToken, Error, Request, Result, Rpc, continuation, mpsc};
use serde_json::{Value, json};

const MESSAGE: &str = r#"Invalid arguments for functions.exec. The tool was not executed. Make a new call with exactly {"input":"..."}. Write the input key only once, with the full source in one string. Do not repeat keys or add other fields."#;

#[derive(Default)]
pub(super) enum Feedback {
    #[default]
    Available,
    Waiting {
        call_id: String,
        arguments: [u8; 32],
        error: Error,
        boundary: bool,
    },
    Sent {
        echo: Option<String>,
    },
}

impl Feedback {
    pub(super) fn timeout(self) -> Result<()> {
        match self {
            Self::Waiting { error, .. } => Err(error),
            _ => Ok(()), // Ordinary client callback grace period expired.
        }
    }

    pub(super) fn observe(&mut self, method: &str, p: &Value, turn: &str) -> Result<bool> {
        match self {
            Self::Waiting {
                error, boundary, ..
            } => {
                if method == "rawResponse/completed" && p["turnId"] == turn {
                    *boundary = true;
                } else if matches!(
                    method,
                    "rawResponseItem/completed"
                        | "thread/compacted"
                        | "error"
                        | "item/agentMessage/delta"
                ) || (method == "turn/completed" && p["turn"]["status"] == "completed")
                    || p["item"]["type"] == "contextCompaction"
                {
                    return Err(error.clone());
                }
            }
            Self::Sent { echo }
                if method == "rawResponseItem/completed"
                    && p["turnId"] == turn
                    && p["item"]["type"] == "function_call_output"
                    && p["item"]["output"] == MESSAGE
                    && echo.as_ref().is_some_and(|id| p["item"]["call_id"] == *id) =>
            {
                *echo = None;
                return Ok(true);
            }
            _ => {}
        }
        Ok(false)
    }

    // Wait for the model-step boundary as well as the callback. Either can
    // arrive first. Never respond to one of several pending callbacks.
    pub(super) fn ready<'a>(
        &self,
        calls: &'a [continuation::Call],
    ) -> Result<Option<&'a continuation::Call>> {
        let Self::Waiting {
            call_id,
            arguments,
            error,
            boundary,
        } = self
        else {
            return Ok(None);
        };
        match calls {
            [] => Ok(None),
            [call]
                if call.custom
                    && call.name == "exec"
                    && call.namespace.as_deref() == Some("functions")
                    && call.id == *call_id
                    && call.arguments == *arguments =>
            {
                Ok(boundary.then_some(call))
            }
            _ => Err(error.clone()),
        }
    }
}

// The collector races this send against cancellation, timeout and further
// notifications. Recheck cancellation after reserving RPC queue capacity.
pub(super) async fn answer(
    rpc: &Rpc,
    request: &Request,
    call: Option<&continuation::Call>,
    outgoing: &mpsc::Sender<Value>,
    cancel: &CancellationToken,
) -> Result<()> {
    let Some(call) = call else {
        return std::future::pending().await;
    };
    let id = serde_json::from_str(&call.rpc_id)?;
    let result = json!({"success":false,"contentItems":[{"type":"inputText", "text":MESSAGE}]});
    rpc.answer_tool_checked(id, result, || {
        if cancel.is_cancelled()
            || request
                .control
                .as_ref()
                .is_some_and(|c| c.interrupt_requested())
        {
            Err(Error::new("REQUEST_CANCELLED", "请求已取消。"))
        } else if outgoing.is_closed() {
            Err(Error::new("STREAM_CONSUMER_CLOSED", "客户端已断开。"))
        } else if rpc.is_closed() {
            Err(Error::new("RPC_CLOSED", "原生连接已关闭。"))
        } else {
            Ok(())
        }
    })
    .await?;
    if let Some(id) = request.request_id {
        crate::service_log::event!(
            "{}",
            json!({"event":"native_tool_arguments_feedback",
            "requestId":id,"tool":"functions.exec"})
        );
    }
    Ok(())
}

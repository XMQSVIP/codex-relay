//! Native callbacks remain unanswered between Responses requests. No history bodies are retained.
use super::{Request, reuse::Session};
use crate::{
    error::{Error, Result},
    rpc::{Rpc, notifications},
};
use serde_json::{Value, json};
use std::borrow::Cow;
use tokio::sync::broadcast;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Call {
    pub id: String,
    pub rpc_id: String,
    pub name: String,
    pub namespace: Option<String>,
    pub custom: bool,
    pub arguments: [u8; 32],
}

// Stream errors during native reconnection are advisory. A non-retryable
// error ends eligibility for new callbacks but cannot confirm cleanup.
pub(super) fn turn_failed(event: &Value, thread: &str, turn: &str) -> bool {
    let p = &event["params"];
    event["method"] == "error"
        && p["threadId"] == thread
        && p["turnId"] == turn
        && p["willRetry"] == false
        && p["error"].is_object()
}

/// Owns native lifetime protection, independently of the HTTP request's Lease.
/// Move the guard into Waiting when yielding tools; dropping an armed guard
/// interrupts only this turn and holds Activity until cleanup has been attempted.
pub(crate) struct TurnGuard {
    pub rpc: Rpc,
    pub thread: String,
    pub turn: String,
    pub owner: Option<crate::profiles::warm::Activity>,
    pub(super) events: Option<notifications::Receiver>,
    completed: bool,
}
impl TurnGuard {
    pub(crate) fn new(
        rpc: Rpc,
        thread: String,
        turn: String,
        events: notifications::Receiver,
        owner: Option<crate::profiles::warm::Activity>,
    ) -> Self {
        Self {
            rpc,
            thread,
            turn,
            owner,
            events: Some(events),
            completed: false,
        }
    }

    // Keep the original receiver through active execution, parking and Drop.
    // Re-subscribing here would discard a completion already queued for this turn.
    pub(super) async fn cleanup(&mut self) -> bool {
        self.cleanup_observed(None, |_, _, _| false).await.is_some()
    }

    pub(super) async fn cleanup_observed(
        &mut self,
        context: Option<&mut super::reuse::Context>,
        observe: impl FnMut(&str, &str, &Value) -> bool,
    ) -> Option<Terminal> {
        if self.completed {
            return Some(Terminal::CleanupOnly);
        }
        interrupt_observed(
            &self.rpc,
            &self.thread,
            &self.turn,
            self.events.as_mut().unwrap(),
            &mut self.completed,
            context,
            observe,
        )
        .await
    }

    /// Transfer protection only after native completion has been confirmed.
    /// The recipient still owns the read lease until it finishes bookkeeping.
    pub fn disarm(&mut self) -> Option<crate::profiles::warm::Activity> {
        self.owner.take()
    }

    fn start_cleanup(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        self.owner.take().map(|owner| {
            let rpc = self.rpc.clone();
            let thread = self.thread.clone();
            let turn = self.turn.clone();
            let completed = self.completed;
            let mut events = self.events.take().unwrap();
            tokio::spawn(async move {
                let clean = completed || interrupt(&rpc, &thread, &turn, &mut events).await;
                rpc.clear_thread_tool_callbacks(&thread);
                if crate::native_cache::enabled() {
                    crate::profiles::resources::close_context(&owner.backend, &owner.slot, &thread)
                        .await;
                } else {
                    let _ = rpc
                        .request("thread/unsubscribe", json!({"threadId":thread}))
                        .await;
                }
                if !clean {
                    owner.retire();
                }
            })
        })
    }
}
impl Drop for TurnGuard {
    fn drop(&mut self) {
        drop(self.start_cleanup());
    }
}

pub(crate) struct Waiting {
    pub guard: TurnGuard,
    invalidated: bool,
    submission_events: Option<notifications::Receiver>,
}

impl Waiting {
    pub(crate) fn wake_parked(&self, signal: &std::sync::Arc<tokio::sync::Notify>) {
        self.guard.events.as_ref().unwrap().wake_parked(signal);
    }

    // Spawn first so cancellation of the monitor cannot strand a lease.
    pub(crate) async fn release_parked(mut self) {
        if let Some(task) = self.guard.start_cleanup() {
            let _ = task.await;
        }
    }

    pub(crate) fn new(guard: TurnGuard) -> Self {
        Self {
            guard,
            invalidated: false,
            submission_events: None,
        }
    }

    pub(crate) async fn cleanup(&mut self) -> bool {
        self.guard.cleanup().await
    }

    /// After the first reply, output and new callbacks may legitimately arrive
    /// while the remaining replies wait for transport capacity. Observe lifetime
    /// changes separately so collection still receives every output and usage event.
    pub(super) fn submission_valid(&mut self) -> bool {
        if self.invalidated || self.guard.completed {
            return false;
        }
        if self.submission_events.is_none() {
            // Subscribe before checking the original queue: resubscribe alone
            // skips queued events, while doing it afterwards leaves a race.
            let events = self.guard.events.as_ref().unwrap().resubscribe();
            if !self.unchanged() {
                return false;
            }
            self.submission_events = Some(events);
        }
        loop {
            match self.submission_events.as_mut().unwrap().try_recv() {
                Ok(event) => {
                    let method = event["method"].as_str();
                    let params = &event["params"];
                    let same_thread = params["threadId"] == self.guard.thread;
                    let same_turn = params
                        .get("turnId")
                        .is_none_or(|id| id.as_str() == Some(self.guard.turn.as_str()));
                    let completed = same_thread
                        && method == Some("turn/completed")
                        && params["turn"]["id"] == self.guard.turn;
                    self.guard.completed |= completed;
                    if completed
                        || turn_failed(&event, &self.guard.thread, &self.guard.turn)
                        || method == Some("bridge/callbackRejected")
                        || (same_thread
                            && (method == Some("thread/closed")
                                || (same_turn
                                    && (method == Some("thread/compacted")
                                        || (matches!(
                                            method,
                                            Some("item/started" | "item/completed")
                                        ) && params["item"]["type"] == "contextCompaction")))))
                    {
                        self.invalidated = true;
                        return false;
                    }
                }
                Err(broadcast::error::TryRecvError::Empty) => return true,
                Err(_) => {
                    self.invalidated = true;
                    return false;
                }
            }
        }
    }

    /// A parked turn may emit status notifications, but cannot change context or
    /// generate more output before the next request owns it. Check at claim as
    /// well as on notifications, so a claim cannot race the parked monitor.
    pub(crate) fn unchanged(&mut self) -> bool {
        if self.invalidated || self.guard.completed || self.guard.rpc.is_closed() {
            return false;
        }
        loop {
            match self.guard.events.as_mut().unwrap().try_recv() {
                Ok(event) => {
                    let method = event["method"].as_str();
                    if method == Some("turn/completed")
                        && event["params"]["threadId"] == self.guard.thread
                        && event["params"]["turn"]["id"] == self.guard.turn
                    {
                        self.guard.completed = true;
                    }
                    if turn_failed(&event, &self.guard.thread, &self.guard.turn)
                        || matches!(
                            method,
                            Some(
                                "turn/completed"
                                    | "thread/closed"
                                    | "thread/compacted"
                                    | "item/agentMessage/delta"
                                    | "item/reasoning/summaryTextDelta"
                                    | "item/reasoning/textDelta"
                                    | "rawResponse/completed"
                                    | "rawResponseItem/completed"
                                    | "item/tool/call"
                                    | "bridge/callbackRejected"
                            )
                        )
                        || (matches!(method, Some("item/started" | "item/completed"))
                            && event["params"]["item"]["type"] == "contextCompaction")
                    {
                        // The background checker releases this lock before
                        // revoking the entry. A racing claim must still see the
                        // invalidity after its triggering event was consumed.
                        self.invalidated = true;
                        return false;
                    }
                }
                Err(broadcast::error::TryRecvError::Empty) => return true,
                Err(_) => {
                    self.invalidated = true;
                    return false;
                }
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct Continuation {
    pub tracker: Option<crate::profiles::resources::Tracker>,
    pub preconnect: Option<crate::profiles::resources::Template>,
    /// Only set before the first thread/start write, never on an unknown RPC outcome.
    pub cancelled_before_start: bool,
    /// The response history was verified before releasing the native guard.
    /// Only client loss may keep this session, under strict prefix matching.
    pub can_recover_disconnect: bool,
    /// Claimed waiting turn. Preparation must validate the whole result batch
    /// before changing live settings or answering any callback.
    pub incoming: Option<Waiting>,
    /// Produced waiting turn. Profiles retains it until delivery is committed;
    /// HTTP completion alone never disarms its native cleanup guard.
    pub waiting: Option<Waiting>,
    /// Moves into TurnGuard at submission and comes back on confirmed completion.
    pub owner: Option<crate::profiles::warm::Activity>,
}

// A terminal confirms cleanup even when the transcript or interrupt receipt
// cannot be verified. None means no terminal and retains the normal Drop guard.
pub(super) enum Terminal {
    CleanupOnly,
    Interrupted,
    Completed,
}

pub(crate) async fn interrupt(
    rpc: &Rpc,
    thread: &str,
    turn: &str,
    events: &mut notifications::Receiver,
) -> bool {
    let mut completed = false;
    interrupt_observed(
        rpc,
        thread,
        turn,
        events,
        &mut completed,
        None,
        |_, _, _| false,
    )
    .await;
    completed
}

async fn interrupt_observed(
    rpc: &Rpc,
    thread: &str,
    turn: &str,
    events: &mut notifications::Receiver,
    completed: &mut bool,
    mut context: Option<&mut super::reuse::Context>,
    mut observe: impl FnMut(&str, &str, &Value) -> bool,
) -> Option<Terminal> {
    use tokio::time::{Duration, Instant, timeout_at};
    let deadline = Instant::now() + Duration::from_secs(5);
    let request = rpc.request("turn/interrupt", json!({"threadId":thread,"turnId":turn}));
    tokio::pin!(request);
    let timeout = tokio::time::sleep_until(deadline);
    tokio::pin!(timeout);
    let mut sent = false;
    let mut accepted = None;
    let mut verified = true;
    loop {
        // Drain queued events before sending an interrupt. Never start a new
        // interrupt just to get a receipt for a terminal already in the queue.
        let event = tokio::select! {
            biased;
            _ = &mut timeout => return None,
            event = events.recv() => match event {
                Ok(event) => event,
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    verified = false;
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => return None,
            },
            result = async { sent = true; request.as_mut().await }, if accepted.is_none() => {
                accepted = Some(result.is_ok());
                continue;
            },
        };
        let p = &event["params"];
        // A compaction start disqualifies recovery, but its completion still
        // belongs in this request's record. Never restore verification here.
        if let Some(context) = context.as_deref_mut()
            && p["threadId"] == thread
            && p["turnId"] == turn
        {
            let _ = context.observe(event["method"].as_str().unwrap_or(""), p, false);
        }
        verified = verified && observe(thread, turn, &event);
        if event["method"] != "turn/completed" || p["threadId"] != thread || p["turn"]["id"] != turn
        {
            continue;
        }
        // Drop may race the receipt wait below. The terminal has already
        // been consumed and must never be awaited a second time.
        *completed = true;
        if !verified || !p["turn"]["error"].is_null() {
            return Some(Terminal::CleanupOnly);
        }
        if p["turn"]["status"] == "completed" {
            return Some(Terminal::Completed);
        }
        if sent && p["turn"]["status"] == "interrupted" {
            // A native acknowledgement may trail the terminal. Keep the
            // original cleanup deadline and never infer success from closure.
            let ack = match accepted {
                Some(ok) => ok,
                None => timeout_at(
                    deadline.min(Instant::now() + Duration::from_millis(250)),
                    request,
                )
                .await
                .is_ok_and(|result| result.is_ok()),
            };
            if ack {
                return Some(Terminal::Interrupted);
            }
        }
        return Some(Terminal::CleanupOnly);
    }
}

pub(crate) fn callback(request: &Request, event: &Value) -> Result<Call> {
    let p = &event["params"];
    if !event["id"].is_string() && !event["id"].is_number() {
        return Err(Error::new(
            "UPSTREAM_INVALID_RESPONSE",
            "工具回调缺少有效 RPC ID。",
        ));
    }
    let (namespace, name) = request
        .client_tool_identity(p["namespace"].as_str(), p["tool"].as_str().unwrap_or(""))
        .ok_or_else(|| Error::new("NATIVE_TOOL_SCOPE", "工具回调不属于当前请求。"))?;
    let id = p["callId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| Error::new("UPSTREAM_INVALID_RESPONSE", "工具回调缺少 callId。"))?;
    Ok(Call {
        id: id.into(),
        rpc_id: event["id"].to_string(),
        arguments: if let Some(action) = request
            .tools
            .iter()
            .filter_map(super::client_actions::definition)
            .find(|a| namespace.is_none() && a.name == name)
        {
            action.digest(&p["arguments"])?
        } else {
            crate::profiles::warm::digest(&p["arguments"])?
        },
        custom: request.is_custom_tool(namespace.as_deref(), &name),
        name,
        namespace,
    })
}

pub(crate) fn calls_match(calls: &[Call], output: &[Value]) -> bool {
    let emitted: Vec<_> = output.iter().filter(|v| is_call(v)).collect();
    !calls.is_empty()
        && calls.len() == emitted.len()
        && calls.iter().all(|call| {
            emitted
                .iter()
                .filter(|v| {
                    v["call_id"] == call.id
                        && super::client_actions::from_call(v)
                            .map_or_else(|| v["name"] == call.name, |a| a.name == call.name)
                        && v["namespace"].as_str() == call.namespace.as_deref()
                        && (v["type"] == "custom_tool_call") == call.custom
                        && argument_digest(v).is_some_and(|digest| digest == call.arguments)
                })
                .count()
                == 1
        })
}

fn is_call(item: &Value) -> bool {
    matches!(
        item["type"].as_str(),
        Some("function_call" | "custom_tool_call")
    ) || super::client_actions::from_call(item).is_some()
}
fn argument_digest(item: &Value) -> Option<[u8; 32]> {
    if let Some(action) = super::client_actions::from_call(item) {
        return action.digest(&action.arguments(item)).ok();
    }
    let arguments = if item["type"] == "custom_tool_call" {
        json!({"input":item["input"].as_str()?})
    } else {
        super::tool_arguments::parse(item["arguments"].as_str()?).ok()?
    };
    crate::profiles::warm::digest(&arguments).ok()
}

pub(crate) fn eligible(output: &[Value]) -> bool {
    output.iter().any(is_call)
        && output.iter().all(|v| {
            !matches!(
                v["type"].as_str(),
                Some("tool_search_call" | "tool_search_output")
            )
        })
        && output
            .iter()
            .filter(|v| is_call(v))
            .all(|v| argument_digest(v).is_some())
}

pub(super) struct ReplyBatch<'a> {
    pub answers: Vec<(Value, Value)>,
    pub trailing: Vec<Cow<'a, Value>>,
}

// Keep the same descriptive fields as the transcript projection. Pass the
// original item to inject_items, never discard unknown execution state.
fn message_provenance(value: &Value) -> bool {
    value.as_object().is_some_and(|metadata| {
        metadata.iter().all(|(key, field)| match key.as_str() {
            "turn_id" => field.is_null() || field.is_string(),
            "create_time" => field.is_null() || field.is_number(),
            "content_item_kinds" | "content_item_metadata" => field.is_null() || field.is_array(),
            _ => false,
        })
    })
}

// Request parsing already checked inline media and the caller's access. Only
// admit parts that inject_items can carry without rewriting or projecting them.
pub(super) fn pending_message(item: &Value) -> bool {
    item["type"] == "message"
        && matches!(item["role"].as_str(), Some("developer" | "user"))
        && item.as_object().is_some_and(|fields| {
            fields.iter().all(|(key, value)| {
                value.is_null()
                    || matches!(key.as_str(), "type" | "id" | "role" | "content" | "status")
                    || (key == "internal_chat_message_metadata_passthrough"
                        && message_provenance(value))
            })
        })
        && (item["id"].is_null() || item["id"].is_string())
        && (item["status"].is_null() || item["status"] == "completed")
        && item["content"].as_array().is_some_and(|parts| {
            !parts.is_empty()
                && parts.iter().all(|part| {
                    let Some(fields) = part.as_object() else {
                        return false;
                    };
                    match part["type"].as_str() {
                        Some("input_text") => fields.len() == 2 && part["text"].is_string(),
                        Some("input_audio") if item["role"] == "user" => {
                            fields.len() == 2 && part["audio_url"].is_string()
                        }
                        Some("input_image") if item["role"] == "user" => {
                            fields.len() == 2 + usize::from(fields.contains_key("detail"))
                                && part["image_url"].is_string()
                        }
                        _ => false,
                    }
                })
        })
}

fn queued_message(item: &Value) -> bool {
    pending_message(item)
        && item["content"]
            .as_array()
            .is_some_and(|parts| parts.iter().any(|part| part["type"] == "input_text"))
}

// Admission already required distinct mail IDs. Accept a native echo only
// for that exact envelope, including any opaque content, in its assigned slot.
pub(super) fn echoed_mail(expected: &Value, actual: &Value) -> bool {
    expected["type"] == "agent_message"
        && expected["id"]
            .as_str()
            .is_some_and(|id| !id.trim().is_empty() && id.len() <= 256)
        && expected.as_object().is_some_and(|fields| fields.len() == 5)
        && actual.as_object().is_some_and(|fields| {
            fields.iter().all(|(key, value)| {
                matches!(
                    key.as_str(),
                    "type" | "id" | "author" | "recipient" | "content"
                ) || (key == "internal_chat_message_metadata_passthrough"
                    && message_provenance(value))
            })
        })
        && ["type", "id", "author", "recipient", "content"]
            .iter()
            .all(|&key| !expected[key].is_null() && expected[key] == actual[key])
}

/// Validate the complete batch before any callback is answered. Supplemental code-mode
/// notifications keep the full-history compatibility path. Both injected tool
/// results and DynamicToolCallResponse carry only the image URL on this RPC.
/// Keep detail in the caller ledger (and digest), never re-encode the image.
pub(super) fn replies<'a>(
    request: &Request,
    session: &Session,
    history: &'a [Value],
    offset: usize,
) -> Option<ReplyBatch<'a>> {
    let mut outputs = std::collections::HashMap::new();
    let mut trailing = Vec::new();
    let enabled = crate::native_cache::enabled();
    for item in history.get(offset..)? {
        if request.repeated_catalog(item) {
            continue;
        }
        if enabled && item["type"] == "configuration_update" {
            // The resolved effort is applied by turn/settings/update before any
            // callback is answered. Keep controls in history, not in the reply count.
            super::request::configuration_effort(item).ok()?;
        } else if enabled && (queued_message(item) || item["type"] == "agent_message") {
            // Pending input is consumed after *all* callbacks. Never move a
            // message from before or between tool results to the end.
            if outputs.len() != session.calls.len() {
                return None;
            }
            trailing.push(Cow::Borrowed(item));
        } else {
            let id = item["call_id"].as_str()?;
            if outputs.insert(id, item).is_some() {
                return None;
            }
        }
    }
    if outputs.len() != session.calls.len() || outputs.is_empty() {
        return None;
    }
    let mut replies = Vec::new();
    for call in &session.calls {
        let item = *outputs.get(call.id.as_str())?;
        let converted;
        let item = if super::client_actions::is_result(item) {
            converted = super::client_actions::function_result(item);
            &converted
        } else {
            item
        };
        if item["type"]
            != if call.custom {
                "custom_tool_call_output"
            } else {
                "function_call_output"
            }
            || item["name"].as_str().is_some_and(|n| n != call.name)
            || item["namespace"]
                .as_str()
                .is_some_and(|n| n != call.namespace.as_deref().unwrap_or("functions"))
        {
            return None;
        }
        let content = if let Some(text) = item["output"].as_str() {
            vec![json!({"type":"inputText","text":text})]
        } else {
            let mut content = Vec::new();
            for part in item["output"].as_array()? {
                match part["type"].as_str()? {
                    "input_text" => {
                        content.push(json!({"type":"inputText","text":part["text"].as_str()?}))
                    }
                    "input_audio" => content
                        .push(json!({"type":"inputAudio","audioUrl":part["audio_url"].as_str()?})),
                    "input_image"
                        if part["detail"].is_null()
                            || matches!(
                                part["detail"].as_str(),
                                Some("auto" | "low" | "high" | "original")
                            ) =>
                    {
                        content.push(
                            json!({"type":"inputImage","imageUrl":part["image_url"].as_str()?}),
                        )
                    }
                    _ => return None,
                }
            }
            content
        };
        let id = serde_json::from_str::<Value>(&call.rpc_id).ok()?;
        let mut result = json!({"success":true});
        result["contentItems"] = Value::Array(content);
        replies.push((id, result));
    }
    Some(ReplyBatch {
        answers: replies,
        trailing,
    })
}

#[cfg(test)]
mod pre_submit_tests;
#[cfg(test)]
mod tests;

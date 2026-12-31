//! Collect one response boundary without releasing or transferring the native turn.
use super::super::{Request, client_actions, continuation, invalid, send, tool_catalog};
use super::{PreparedTurn, TurnOutput, input_echoes::InputEchoes};
use crate::{
    error::{Error, Result},
    rpc::Rpc,
};
use serde_json::Value;
use std::{collections::HashSet, sync::LazyLock, time::Duration};
use tokio::{sync::mpsc, time::Instant};
use tokio_util::sync::CancellationToken;

mod exec_feedback;
mod hidden_tool;
use exec_feedback::Feedback;

const CALLBACK_GRACE: Duration = Duration::from_secs(5);
const TERMINAL_GRACE: Duration = Duration::from_secs(5);
const TOOL_IDLE_SECS: u64 = 120;

static OUTPUT_IDLE_TIMEOUT: LazyLock<Option<Duration>> = LazyLock::new(|| {
    output_idle_timeout(
        std::env::var("BRIDGE_NATIVE_OUTPUT_IDLE_SECS")
            .ok()
            .as_deref(),
    )
});

fn output_idle_timeout(value: Option<&str>) -> Option<Duration> {
    value
        .and_then(|s| s.parse().ok())
        .filter(|s| (30..=1800).contains(s))
        .map(Duration::from_secs)
}

enum Phase {
    Initial,
    ToolReply,
    Reasoning(Option<String>),
    AfterReasoning { id: String, since: Instant },
    Tool,
    Message,
    AfterInterimMessage,
    Finishing,
}

impl Phase {
    fn observe(self, method: &str, p: &Value, client_tools: bool) -> Self {
        let item = &p["item"];
        match (method, item["type"].as_str()) {
            ("item/started", Some("dynamicToolCall")) => Self::Tool,
            ("item/started", Some("webSearch" | "imageGeneration" | "contextCompaction"))
                if matches!(self, Self::AfterReasoning { .. }) =>
            {
                Self::Finishing
            }
            ("item/started", Some("webSearch" | "imageGeneration" | "contextCompaction"))
                if matches!(self, Self::ToolReply) =>
            {
                Self::Initial
            }
            ("item/started", Some("reasoning")) => {
                let id = item["id"]
                    .as_str()
                    .filter(|s| client_tools && !s.is_empty() && s.len() <= 256);
                match &self {
                    Self::AfterReasoning { id: done, .. } if Some(done.as_str()) == id => self,
                    // Overlapping or unidentified items are not reliable evidence of a gap.
                    Self::Reasoning(active) if active.as_deref() != id => Self::Reasoning(None),
                    _ => Self::Reasoning(id.map(str::to_owned)),
                }
            }
            // app-server can withhold the entire function call (including its
            // start) until the arguments are complete. Only a matching sealed
            // reasoning item can end the long wait before that callback arrives.
            ("rawResponseItem/completed", Some("reasoning")) => match self {
                Self::Reasoning(Some(id))
                    if item["id"] == id
                        && (item["status"].is_null() || item["status"] == "completed") =>
                {
                    Self::AfterReasoning {
                        id,
                        since: Instant::now(),
                    }
                }
                Self::Reasoning(_) | Self::AfterReasoning { .. } | Self::Tool => self,
                _ => Self::Reasoning(None),
            },
            ("item/reasoning/textDelta" | "item/reasoning/summaryTextDelta", _)
                if p["delta"].as_str().is_some_and(|s| !s.is_empty()) =>
            {
                match self {
                    Self::Reasoning(Some(ref id)) if p["itemId"] == *id => self,
                    Self::AfterReasoning { ref id, .. } if p["itemId"] == *id => self,
                    _ => Self::Reasoning(None),
                }
            }
            ("item/started", Some("agentMessage")) => Self::Message,
            ("item/agentMessage/delta", _)
                if p["delta"].as_str().is_some_and(|s| !s.is_empty()) =>
            {
                Self::Message
            }
            // Raw events also echo user and developer input before any model activity.
            ("rawResponseItem/completed", Some("message")) if p["item"]["role"] == "assistant" => {
                // A finished progress update may precede silent reasoning or a tool call.
                // Require explicit, non-empty interim output before extending the wait.
                if matches!(
                    item["phase"].as_str(),
                    Some("commentary" | "partial_answer")
                ) && (item["status"].is_null() || item["status"] == "completed")
                    && item["content"].as_array().is_some_and(|parts| {
                        parts.iter().any(|part| {
                            part["type"] == "output_text"
                                && part["text"].as_str().is_some_and(|s| !s.is_empty())
                        })
                    })
                {
                    Self::AfterInterimMessage
                } else {
                    Self::Message
                }
            }
            ("rawResponse/completed", _) => Self::Finishing,
            _ => self,
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Self::Initial => "等待首个有效输出",
            Self::ToolReply => "等待原生后端确认已提交的客户端工具结果",
            Self::Reasoning(_) => "等待推理后续输出",
            Self::AfterReasoning { .. } => "推理项已结束，等待下一项输出或完整工具调用",
            Self::Tool => "等待工具调用完成",
            Self::Message => "等待消息后续输出",
            Self::AfterInterimMessage => "等待中间消息后的下一步输出",
            Self::Finishing => "等待原生轮次结束",
        }
    }
}

// Repeated or alternating status events cannot extend the deadline. A sealed
// reasoning item starts a separate short wait without resetting the long one.
#[derive(Default)]
struct IdleWindow {
    progress: Option<Instant>,
    reasoning: Option<Instant>,
    tool: Option<Instant>,
    message: Option<Instant>,
    finishing: Option<Instant>,
}

impl IdleWindow {
    fn deadline(&mut self, progress: Instant, phase: &Phase) -> (Instant, Duration) {
        if let Some(limit) = *OUTPUT_IDLE_TIMEOUT {
            return (progress + limit, limit);
        }
        if self.progress != Some(progress) {
            *self = Self {
                progress: Some(progress),
                ..Self::default()
            };
        }
        let (start, seconds) = match phase {
            Phase::Initial => (progress, 300),
            // Collection starts after the entire client result batch has been
            // submitted. Never charge time spent executing a client tool here.
            Phase::ToolReply => (progress, 60),
            // Seeing a reasoning marker after an interim message must not buy a second window.
            Phase::Reasoning(_) | Phase::AfterInterimMessage => {
                (*self.reasoning.get_or_insert_with(Instant::now), 1200)
            }
            Phase::AfterReasoning { since, .. } => (*since, TOOL_IDLE_SECS),
            Phase::Tool => (*self.tool.get_or_insert_with(Instant::now), TOOL_IDLE_SECS),
            Phase::Message => (*self.message.get_or_insert_with(Instant::now), 300),
            Phase::Finishing => (*self.finishing.get_or_insert_with(Instant::now), 300),
        };
        let limit = Duration::from_secs(seconds);
        (start + limit, limit)
    }
}

fn inactive(status: &Value) -> bool {
    matches!(
        status["type"].as_str(),
        Some("idle" | "systemError" | "notLoaded")
    )
}

// A thread status notification has no turn ID and normally precedes
// turn/completed. Only investigate a missing terminal after a grace period.
// A failed read is inconclusive. Never fetch the transcript or start a turn.
async fn still_inactive(rpc: &Rpc, thread: &str) -> bool {
    tokio::time::sleep(TERMINAL_GRACE).await;
    rpc.request_timeout(
        "thread/read",
        serde_json::json!({"threadId":thread,"includeTurns":false}),
        Duration::from_secs(3),
    )
    .await
    .is_ok_and(|v| v["thread"]["id"] == thread && inactive(&v["thread"]["status"]))
}

// Inspect before Output::interrupted discards unfinished items. No callbacks,
// hidden input (including an unexpected abort marker), or hosted tool state
// may be inferred from a text-only response after that filtering.
fn interrupt_safe_event(method: &str, p: &Value, turn: &str) -> bool {
    let item = &p["item"];
    match method {
        "rawResponseItem/completed" => {
            p["turnId"] == turn
                && (item["type"] == "reasoning"
                    || (item["type"] == "message" && item["role"] == "assistant"))
                && (item["status"].is_null() || item["status"] == "completed")
        }
        "item/started" | "item/completed" => {
            p["turnId"] == turn
                && matches!(item["type"].as_str(), Some("agentMessage" | "reasoning"))
        }
        "item/agentMessage/delta"
        | "item/reasoning/summaryTextDelta"
        | "item/reasoning/summaryPartAdded"
        | "item/reasoning/textDelta" => p["turnId"] == turn,
        "turn/completed" => p["turn"]["error"].is_null(),
        "rawResponse/completed" | "thread/compacted" | "model/rerouted" | "error" => false,
        _ => !method.starts_with("item/"),
    }
}

// Carry the same checks and output accounting through cancellation. An RPC
// receipt alone cannot tell us which items entered the native transcript.
#[derive(Default)]
pub(super) struct Transcript {
    pub wire_step: Option<super::reuse::WireStep>,
    pub safe: bool,
    pub response_finished: bool,
    pub initial_timeout: bool,
    saw_output_event: bool,
    budget_items: HashSet<[u8; 32]>,
}

// Both the live stream and disconnect cleanup must consume the same evidence.
// Preserve Output's duplicate-ID checks for non-assistant input messages.
fn consume_echo(
    echoes: &mut Option<InputEchoes<'_>>,
    event: &Value,
    turn: &str,
    output: &mut super::events::Output,
    request: &Request,
) -> Result<bool> {
    let Some(echoes) = echoes else {
        return Ok(false);
    };
    let params = &event["params"];
    let handled = echoes.consume(event["method"].as_str().unwrap_or_default(), params, turn);
    if handled && let InputEchoes::Tools(tools) = echoes {
        tools.skip_repeated_catalogs(request);
    }
    if handled
        && matches!(
            params["item"]["type"].as_str(),
            Some("message" | "agent_message")
        )
    {
        output.register_finished(&params["item"])?;
    }
    Ok(handled)
}

impl Transcript {
    // A callback result or a sealed assistant item can arrive while draining
    // the interrupt. Collect exactly the same evidence on both paths. The
    // step is committed only if the resulting session can be retained.
    fn observe_echo(
        &mut self,
        echoes: &mut Option<InputEchoes<'_>>,
        event: &Value,
        turn: &str,
        output: &mut super::events::Output,
        request: &Request,
    ) -> Result<bool> {
        let ready = echoes.as_ref().is_none_or(InputEchoes::confirmed);
        let echo = consume_echo(echoes, event, turn, output, request)?;
        if let Some(step) = &mut self.wire_step {
            if echo && matches!(echoes, Some(InputEchoes::Confirmed)) {
                step.confirm_user_echo();
            }
            let verified = echo && echoes.as_ref().is_some_and(InputEchoes::verifiable);
            step.observe(
                event["method"].as_str().unwrap_or_default(),
                &event["params"],
                turn,
                ready,
                verified,
            );
        }
        Ok(echo)
    }

    fn observe(
        &mut self,
        method: &str,
        p: &Value,
        turn: &str,
        tracker: Option<&crate::profiles::resources::Tracker>,
    ) -> Result<()> {
        // Confirmed input echoes are consumed separately. A late item, even
        // an unfinished delta discarded on interrupt, rules out an exact retry.
        if method.starts_with("item/")
            || matches!(
                method,
                "rawResponseItem/completed" | "rawResponse/completed"
            )
        {
            self.saw_output_event = true;
            if self.initial_timeout {
                self.safe = false;
            }
        }
        if method == "rawResponse/completed" {
            self.response_finished = true;
        } else {
            self.safe &= interrupt_safe_event(method, p, turn);
        }
        if method == "rawResponseItem/completed"
            && let Some(tracker) = tracker
        {
            let digest = crate::profiles::warm::digest(&p["item"])?;
            if self.budget_items.insert(digest) {
                tracker.output(crate::media::json_size(&p["item"])?);
            }
        }
        Ok(())
    }

    pub(super) async fn drain_interrupt(
        &mut self,
        guard: &mut continuation::TurnGuard,
        request: &Request,
        output: &mut super::events::Output,
        tracker: Option<&crate::profiles::resources::Tracker>,
        native_context: &mut super::reuse::Context,
        input_echoes: &mut Option<InputEchoes<'_>>,
    ) -> Option<continuation::Terminal> {
        guard
            .cleanup_observed(Some(native_context), |thread, turn, event| {
                let p = &event["params"];
                let Some(method) = event["method"].as_str() else {
                    return false;
                };
                if p["threadId"] != thread
                    || p.get("turnId").is_some_and(|id| id != turn)
                    || (method == "turn/completed" && p["turn"]["id"] != turn)
                    || matches!(method, "thread/closed" | "bridge/callbackRejected")
                {
                    return false;
                }
                match self.observe_echo(input_echoes, event, turn, output, request) {
                    Ok(true) => return input_echoes.as_ref().is_some_and(InputEchoes::verifiable),
                    Err(_) => return false,
                    Ok(false) => {}
                }
                self.observe(method, p, turn, tracker).is_ok()
                    && self.safe
                    && output.consume(event, request).is_ok()
            })
            .await
    }
}

pub(super) async fn collect(
    rpc: &Rpc,
    request: &Request,
    outgoing: &mpsc::Sender<Value>,
    cancel: &CancellationToken,
    prepared: &mut PreparedTurn<'_>,
    state: &mut TurnOutput,
) -> Result<()> {
    let PreparedTurn {
        guard,
        native_context,
        tracker,
        input_echoes,
        can_keep_tools,
        ..
    } = prepared;
    let thread = guard.thread.as_str();
    let turn = guard.turn.as_str();
    let notifications = guard.events.as_mut().unwrap();
    let can_keep_tools = *can_keep_tools;
    let track_callbacks = can_keep_tools || request.is_custom_tool(Some("functions"), "exec");
    let mut feedback = Feedback::Available;
    let TurnOutput {
        output,
        steering,
        callbacks,
        turn_ended,
        clean_interrupt,
        transcript,
    } = state;
    transcript.safe = crate::native_cache::enabled() && !request.json_object();

    let resumed_tools = matches!(input_echoes, Some(InputEchoes::Tools(_)));
    let client_tools = request.tool_choice != "none"
        && request.tools.iter().any(|tool| {
            matches!(
                tool["type"].as_str(),
                Some("function" | "custom" | "namespace" | "tool_search")
            ) || client_actions::definition(tool).is_some()
        });
    let progress = rpc
        .native_progress
        .as_ref()
        .filter(|_| client_tools)
        .and_then(|monitor| {
            monitor.watch(thread, turn, prepared.model_started_at, request.request_id?)
        });
    let mut probe = if client_tools && OUTPUT_IDLE_TIMEOUT.is_none() {
        hidden_tool::Probe::new(
            rpc.native_log_dir.as_deref(),
            thread,
            turn,
            prepared.model_started_at,
        )
    } else {
        None
    };
    let mut phase = if resumed_tools {
        Phase::ToolReply
    } else {
        Phase::Initial
    };
    let mut terminal_error: Option<(Instant, Error)> = None;
    let mut status_check = None;
    let mut window = IdleWindow::default();
    let mut response_boundary = false;
    let mut callback_deadline = None;
    for event in output.created() {
        send(outgoing, event, cancel).await?;
    }
    let idle = tokio::time::sleep_until(window.deadline(output.last_progress_at, &phase).0);
    tokio::pin!(idle);
    loop {
        let (effective, stage) = if native_context.unfinished() {
            (&Phase::Finishing, "等待原生压缩完成")
        } else if output.has_pending_native_tools() {
            (&Phase::Finishing, "等待原生工具结果")
        } else if !callbacks.is_empty() || output.has_calls() {
            (&Phase::Finishing, "等待工具调用响应结束")
        } else if resumed_tools && matches!(phase, Phase::Initial) {
            (&phase, "等待工具结果回传后的首个有效输出")
        } else {
            (&phase, phase.label())
        };
        let (expires, idle_timeout) = window.deadline(output.last_progress_at, effective);
        let expires = terminal_error
            .as_ref()
            .map_or(expires, |(at, _)| expires.min(*at));
        // Shorter phases must take effect immediately. Longer deadlines can
        // be rechecked on wakeup without resetting the timer for each token.
        if expires < idle.deadline() {
            idle.as_mut().reset(expires);
        }
        let ready = if terminal_error.is_none() {
            feedback.ready(callbacks)?
        } else {
            None
        };
        let event = tokio::select! {
            // Cancellation can race an already queued terminal event. Observe
            // it first; cleanup still consumes that event to confirm the turn.
            biased;
            _ = cancel.cancelled() => return Err(Error::new("REQUEST_CANCELLED", "请求已取消。")),
            _ = outgoing.closed() => return Err(Error::new("STREAM_CONSUMER_CLOSED", "客户端已断开。")),
            _ = rpc.closed() => return Err(Error::new("RPC_CLOSED", "原生后端已断开。")),
            _ = &mut idle => {
                if expires <= Instant::now() {
                    if let Some((_, error)) = terminal_error {
                        return Err(error);
                    }
                    transcript.initial_timeout = matches!(effective, Phase::Initial)
                        && !transcript.saw_output_event;
                    if let Some(progress) = &progress {
                        progress.report_timeout();
                    }
                    return Err(Error::new("UPSTREAM_TIMEOUT", &format!(
                        "原生请求连续 {} 秒没有有效输出，已超时。超时阶段为{stage}。中转站未自动重发请求。",
                        idle_timeout.as_secs()
                    )));
                }
                idle.as_mut().reset(expires);
                continue;
            }
            _ = async {
                if let Some(at) = callback_deadline {
                    tokio::time::sleep_until(at).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => return feedback.timeout(),
            event = notifications.recv() => {
                event.map_err(crate::rpc::notifications::stream_error)?
            }
            // Cancellation, authoritative RPCs and existing deadlines always win.
            stalled = async {
                if let Some(probe) = &mut probe
                    && let Some(at) = probe.wake(effective, output.last_progress_at)
                {
                    tokio::time::sleep_until(at).await;
                    return probe.check(output.last_progress_at, request.request_id).await;
                }
                std::future::pending().await
            }, if probe.is_some() && terminal_error.is_none() => {
                if stalled {
                    transcript.safe = false;
                    if let Some(progress) = &progress {
                        progress.report_timeout();
                    }
                    return Err(Error::new("UPSTREAM_TIMEOUT", &format!(
                        "原生程序已开始接收函数调用，连续 {TOOL_IDLE_SECS} 秒未收到完整调用。未交付该调用，中转站未自动重发请求。"
                    )));
                }
                continue;
            }
            ended = async {
                match &mut status_check {
                    Some(check) => check.await,
                    None => std::future::pending().await,
                }
            } => {
                status_check = None;
                if ended {
                    return Err(Error::new("UPSTREAM_INVALID_RESPONSE",
                        "工具结果已提交，原生线程已停止活动，但未收到本轮结束通知。中转站未自动重发请求。"));
                }
                continue;
            }
            sent = exec_feedback::answer(rpc, request, ready, outgoing, cancel) => {
                sent?;
                // Validation feedback is native-only history. A later client
                // turn must rebuild from its own visible transcript.
                native_context.invalidate();
                feedback = Feedback::Sent { echo: callbacks.pop().map(|c| c.id) };
                callback_deadline = None;
                continue;
            }
        };
        let method = event["method"].as_str().unwrap_or("");
        if method == "bridge/callbackRejected" {
            return Err(Error::new(
                "NATIVE_CALLBACK_DENIED",
                "原生请求了未开放的服务器能力。",
            ));
        }
        let p = &event["params"];
        // Media is validated from inline data only. savedPath describes a file
        // managed by Codex (often under its home), never a relay file to read.
        if p["threadId"] != thread {
            continue;
        }
        if method == "thread/closed" {
            return Err(Error::new("NATIVE_THREAD_CLOSED", "原生对话线程已关闭。"));
        }
        if p.get("turnId").is_some_and(|v| v != turn) {
            continue;
        }
        if method == "turn/completed" && p["turn"]["id"] != turn {
            continue;
        }
        // Native cleanup and output validity are independent. Record the
        // matching terminal event before adapters can reject incomplete tools.
        // Once consumed, this confirmation cannot be awaited again on error.
        if method == "turn/completed" {
            *turn_ended = true;
        }
        if continuation::turn_failed(&event, thread, turn) {
            // Keep collecting usage and the authoritative terminal. Repeated
            // errors must not extend this wait or publish a pending callback.
            terminal_error.get_or_insert_with(|| {
                (
                    Instant::now() + TERMINAL_GRACE,
                    crate::execution::native_failure(&p["error"]),
                )
            });
            transcript.safe = false;
            callback_deadline = None;
            status_check = None;
        } else if resumed_tools && method == "thread/status/changed" {
            if p["status"]["type"] == "active" {
                status_check = None;
            } else if inactive(&p["status"]) && terminal_error.is_none() && status_check.is_none() {
                status_check = Some(Box::pin(still_inactive(rpc, thread)));
            }
        } else if status_check.is_some()
            && p["turnId"] == turn
            && (method.starts_with("item/") || method == "rawResponseItem/completed")
        {
            status_check = None;
        }
        if p["turnId"] == turn {
            phase = phase.observe(method, p, client_tools);
        }
        native_context.observe(method, p, output.has_calls() || !callbacks.is_empty())?;
        if let Some((_, error)) = &terminal_error {
            match method {
                "turn/completed" if p["turn"]["error"].is_object() => {
                    return Err(crate::execution::native_failure(&p["turn"]["error"]));
                }
                "turn/completed" => return Err(error.clone()),
                "rawResponse/completed" => {
                    output.consume(&event, request)?;
                }
                _ => {}
            }
            continue;
        }
        if native_context.checkpoint().is_some() {
            transcript.wire_step = None;
        }
        if let Some(step) = &mut transcript.wire_step
            && matches!(input_echoes, Some(InputEchoes::User(_)))
            && step.before_user_echo(method, p, turn)
        {
            transcript.observe(method, p, turn, tracker.as_ref())?;
            continue;
        }
        let echo = transcript.observe_echo(input_echoes, &event, turn, output, request)?;
        if echo
            && p["turnId"] == turn
            && matches!(phase, Phase::ToolReply)
            && matches!(input_echoes, Some(InputEchoes::Tools(tools)) if tools.acknowledged())
        {
            phase = Phase::Initial;
        }
        // The initial turn/start userMessage is not an in-flight turn/steer.
        // Keep observing callbacks and unexpected input as before.
        if request.control.is_some()
            && (!echo || matches!(input_echoes, Some(InputEchoes::Tools(_))))
        {
            steering.observe(method, p, turn);
        }
        if echo {
            continue;
        }
        transcript.observe(method, p, turn, tracker.as_ref())?;
        if feedback.observe(method, p, turn)? {
            continue;
        }
        if method == "item/tool/call"
            && request
                .client_tool_identity(p["namespace"].as_str(), p["tool"].as_str().unwrap_or(""))
                .is_none()
        {
            return Err(tool_catalog::scope_error(
                "原生工具不属于调用方注册的函数。",
                p["namespace"].as_str(),
                p["tool"].as_str().unwrap_or(""),
            ));
        }
        if method == "item/tool/call" && track_callbacks {
            if p["turnId"] != turn {
                return Err(invalid("原生工具回调轮次不匹配。"));
            }
            let callback = continuation::callback(request, &event)?;
            if callbacks
                .iter()
                .any(|c: &continuation::Call| c.id == callback.id || c.rpc_id == callback.rpc_id)
            {
                return Err(invalid("原生返回重复工具回调。"));
            }
            callbacks.push(callback);
            // A validated callback can arrive before its raw output item.
            output.record_model_activity();
        }
        let values = match output.consume(&event, request) {
            Ok(values) => values,
            Err(error) => {
                if matches!(feedback, Feedback::Available)
                    && p["turnId"] == turn
                    && let Some((call_id, arguments)) = output.rejected_exec.take()
                {
                    feedback = Feedback::Waiting {
                        call_id,
                        arguments,
                        error,
                        boundary: false,
                    };
                    callback_deadline = Some(Instant::now() + CALLBACK_GRACE);
                    continue;
                }
                return Err(error);
            }
        };
        for value in values {
            send(outgoing, value, cancel).await?;
        }
        // A Responses request ends at the upstream response boundary when tools
        // are yielded. Never answer callbacks with fabricated tool results.
        if method == "rawResponse/completed" && output.has_calls() {
            response_boundary = true;
        }
        // Native tools can run alongside client callbacks. Their model-response
        // boundary is not the end of execution; wait for the native result before
        // starting the callback grace period or handing the response to the client.
        if output.has_pending_native_tools() {
            callback_deadline = None;
        } else if response_boundary && callback_deadline.is_none() {
            callback_deadline = Some(Instant::now() + CALLBACK_GRACE);
        }
        if (response_boundary
            && !output.has_pending_native_tools()
            && (!can_keep_tools
                || !native_context.reusable()
                || !output.can_retain_tools()
                || continuation::calls_match(callbacks, output.items())))
            || method == "turn/completed"
        {
            if method == "turn/completed"
                && p["turn"]["status"] == "interrupted"
                && request
                    .control
                    .as_ref()
                    .is_some_and(|c| c.interrupt_requested())
            {
                *clean_interrupt = transcript.safe
                    && !transcript.response_finished
                    && p["turn"]["error"].is_null()
                    && callbacks.is_empty()
                    && !output.has_calls()
                    && !output.has_pending_native_tools();
                output.interrupted();
                return Ok(());
            }
            if method == "turn/completed" && p["turn"]["status"] != "completed" {
                return Err(crate::execution::native_failure(&p["turn"]["error"]));
            }
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests;

#[test]
fn interrupt_rejects_hidden_input_and_even_unfinished_tools() {
    use serde_json::json;
    let safe = |method, item: Value| {
        interrupt_safe_event(method, &json!({"turnId":"turn", "item":item}), "turn")
    };
    assert!(safe("item/agentMessage/delta", Value::Null));
    assert!(safe(
        "rawResponseItem/completed",
        json!({"type":"reasoning"})
    ));
    for kind in [
        "webSearch",
        "imageGeneration",
        "dynamicToolCall",
        "contextCompaction",
        "unknown",
    ] {
        assert!(!safe("item/started", json!({"type":kind})));
    }
    for item in [
        json!({"type":"message", "role":"user"}),
        json!({"type":"message", "role":"developer"}),
        json!({"type":"message", "role":"assistant", "status":"incomplete"}),
        json!({"type":"function_call"}),
        json!({"type":"custom_tool_call_output"}),
    ] {
        assert!(!safe("rawResponseItem/completed", item));
    }
    assert!(!safe("item/tool/call", Value::Null));
}

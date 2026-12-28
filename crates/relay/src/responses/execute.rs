//! Native turn orchestration: prepare once, collect events, then settle ownership.
//! HTTP delivery and request leases remain in the Responses adapter.
use super::{
    Request, continuation,
    control::{CacheHistory, Steering},
    events, reuse, send,
};
use crate::{error::Result, provider::Provider, rpc::Rpc, streaming::StreamSummary};
use serde_json::Value;
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

mod input_echoes;
mod prepare;
mod stream;
#[cfg(test)]
mod tests;
mod tool_echoes;

// The turn guard travels with its event receiver across tool waits. Dropping it
// retains process protection until interruption/cleanup has been attempted.
struct PreparedTurn<'a> {
    wire_prefix: reuse::WirePrefix,
    model_started_at: u64,
    guard: continuation::TurnGuard,
    directory: Option<PathBuf>,
    native_context: reuse::Context,
    tracker: Option<crate::profiles::resources::Tracker>,
    input_echoes: Option<input_echoes::InputEchoes<'a>>,
    can_keep_tools: bool,
    default_effort: Option<String>,
    default_summary: Option<String>,
    default_service_tier: Option<Option<String>>,
}

struct TurnOutput {
    output: events::Output,
    steering: Steering,
    callbacks: Vec<continuation::Call>,
    turn_ended: bool,
    clean_interrupt: bool,
    transcript: stream::Transcript,
}

// After a stream failure the client can replay the full history through a
// finished reasoning item. It was injected, not produced by this running
// turn. Only retain it for a subsequent exact prefix match plus a new user turn.
fn recoverable_input(request: &Request, history: &[Value]) -> bool {
    let Some((last, prior)) = history.split_last() else {
        return false;
    };
    if last["role"] == "user" {
        return reuse::text_history(std::slice::from_ref(last));
    }
    if !request.replayed_reasoning || !request.omitted.is_empty() || last["type"] != "reasoning" {
        return false;
    }
    let Some(id) = last["id"].as_str().filter(|id| !id.trim().is_empty()) else {
        return false;
    };
    if !last["encrypted_content"]
        .as_str()
        .is_some_and(|s| !s.trim().is_empty())
        || !last["encrypted_function_args"].is_null()
        || !last["agent"].is_null()
        || prior.iter().any(|item| item["id"] == id)
    {
        return false;
    }
    // Admission already verifies call/result pairing. Do not let an appended
    // reasoning item hide media input or an unfinished tool in the last turn.
    for item in prior.iter().rev() {
        match item["type"].as_str() {
            Some("message") if item["role"] == "user" => {
                return (item["status"].is_null() || item["status"] == "completed")
                    && reuse::text_history(std::slice::from_ref(item));
            }
            Some("message")
                if item["role"] == "assistant"
                    && reuse::text_history(std::slice::from_ref(item)) => {}
            Some("configuration_update" | "reasoning" | "function_call" | "custom_tool_call") => {}
            Some("function_call_output" | "custom_tool_call_output")
                if item["call_id"].is_string()
                    && (item["output"].is_string()
                        || item["output"].as_array().is_some_and(|parts| {
                            parts.iter().all(|p| p["type"] == "input_text")
                        })) => {}
            _ => return false,
        }
    }
    false
}

pub async fn run(
    rpc: &Rpc,
    provider: &Provider,
    cwd: &Path,
    request: &Request,
    history: &[Value],
    outgoing: mpsc::Sender<Value>,
    cancel: CancellationToken,
) -> Result<StreamSummary> {
    run_profiled(
        rpc, provider, cwd, request, history, outgoing, cancel, None, None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_profiled(
    rpc: &Rpc,
    provider: &Provider,
    cwd: &Path,
    request: &Request,
    history: &[Value],
    outgoing: mpsc::Sender<Value>,
    cancel: CancellationToken,
    timing: Option<&mut crate::execution::PreflightTiming<'_>>,
    reuse: Option<reuse::Reuse<'_>>,
) -> Result<StreamSummary> {
    run_with_history(
        rpc,
        provider,
        cwd,
        request,
        reuse::History::new(history),
        outgoing,
        cancel,
        timing,
        reuse,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_with_history(
    rpc: &Rpc,
    provider: &Provider,
    cwd: &Path,
    request: &Request,
    ledger: reuse::History<'_>,
    outgoing: mpsc::Sender<Value>,
    cancel: CancellationToken,
    mut timing: Option<&mut crate::execution::PreflightTiming<'_>>,
    mut reuse: Option<reuse::Reuse<'_>>,
    mut prefix: Option<super::RebuildPrefix>,
) -> Result<StreamSummary> {
    let history = ledger.items();
    let resolved = request.with_history(history)?;
    let request = &resolved;
    let mut prepared = prepare::prepare_turn(
        rpc,
        provider,
        cwd,
        request,
        ledger,
        &outgoing,
        &cancel,
        timing.as_deref_mut(),
        &mut reuse,
        prefix.as_mut(),
    )
    .await?;
    let mut collected = TurnOutput {
        output: events::Output::new(request),
        steering: Steering::default(),
        callbacks: Vec::new(),
        turn_ended: false,
        clean_interrupt: false,
        transcript: Default::default(),
    };
    collected.output.model_started_at = Some(prepared.model_started_at);
    // Keep all guards in this future while collecting. A response boundary may
    // hand off a still-running turn; only turn/completed confirms native cleanup.
    let inherited_checkpoint = prepared.native_context.checkpoint();
    if let Some(prefix) = prefix {
        prepared.native_context = reuse::Context::new(Some(prefix.digest));
        collected.output.record_prefix_usage(prefix.usage);
    } else if inherited_checkpoint.is_some() {
        collected.output.native_compaction();
    } else if prepared.can_keep_tools
        && request.client_session.is_some()
        && request.isolated_tools()
    {
        collected.transcript.wire_step = reuse
            .as_ref()
            .map(|r| reuse::WireStep::new((&r.defaults).into()));
    }
    let work = stream::collect(
        rpc,
        request,
        &outgoing,
        &cancel,
        &mut prepared,
        &mut collected,
    )
    .await;
    let work = if provider.is_siwc() {
        work.map_err(crate::profiles::siwc::request_error)
    } else {
        work
    };
    let PreparedTurn {
        mut wire_prefix,
        guard: mut turn_guard,
        mut directory,
        mut native_context,
        can_keep_tools,
        mut input_echoes,
        tracker,
        default_effort,
        default_summary,
        default_service_tier,
        ..
    } = prepared;
    let thread = turn_guard.thread.clone();
    let turn = turn_guard.turn.clone();
    let TurnOutput {
        mut output,
        steering,
        callbacks,
        turn_ended,
        clean_interrupt,
        mut transcript,
    } = collected;
    // Final output validation must join the same failure/cleanup path as stream
    // errors, before a live turn can be parked or a success summary is returned.
    let work = work.and_then(|()| output.validate_completed());
    if let Some(control) = &request.control {
        control.finish();
    }
    // A shared host cannot be killed to cancel one caller. Wait for that turn's
    // completion event; an uncertain interruption retires the host after draining.
    let mut cleanup_confirmed = turn_ended;
    let cache_history = request
        .control
        .as_ref()
        .map_or(CacheHistory::Original, |c| c.cache_history(&steering));
    let replayable = reuse::has_replay_identity(request, output.items());
    // Native compaction leaves the client transcript intact. Retention is
    // bounded by the worker's thread and byte budgets, not transcript length.
    let parked = can_keep_tools
        && replayable
        && matches!(cache_history, CacheHistory::Original)
        && native_context.reusable()
        && !turn_ended
        && work.is_ok()
        && output.can_retain_tools()
        && !cancel.is_cancelled()
        && continuation::calls_match(&callbacks, output.items());
    // A checkpoint inherited from a matched session is already paired with
    // its client history. Transcript rejects fresh compaction events both
    // during this request and while draining a disconnected turn.
    let candidate = can_keep_tools
        && transcript.safe
        && request.client_session.is_some()
        && !request.scoped_fork
        && match &input_echoes {
            Some(echoes) => echoes.verifiable(),
            None => recoverable_input(request, history),
        }
        && callbacks.is_empty()
        && !output.has_calls()
        && !output.has_pending_native_tools()
        && native_context.reusable();
    let original = matches!(cache_history, CacheHistory::Original);
    // Only a local initial idle deadline can qualify. Provider errors with the
    // same code, partial generations and unverified callbacks stay terminal.
    let initial_timeout = transcript.initial_timeout
        && work.as_ref().is_err_and(|e| e.code == "UPSTREAM_TIMEOUT")
        && output.items().is_empty()
        && request.omitted.is_empty()
        && !cancel.is_cancelled();
    let disconnected = request.client_disconnected()
        && work
            .as_ref()
            .is_err_and(|e| crate::execution::cancelled(&e.code));
    let mut recovered = false;
    if !turn_ended && candidate && original && (disconnected || initial_timeout) {
        let terminal = transcript
            .drain_interrupt(
                &mut turn_guard,
                request,
                &mut output,
                tracker.as_ref(),
                &mut native_context,
                &mut input_echoes,
            )
            .await;
        cleanup_confirmed = terminal.is_some();
        recovered = match terminal {
            Some(continuation::Terminal::Interrupted) if !transcript.response_finished => {
                output.interrupted();
                true
            }
            Some(continuation::Terminal::Completed) => !initial_timeout,
            _ => false,
        } && output.validate_completed().is_ok();
    } else if !parked && !turn_ended && (output.has_calls() || work.is_err()) {
        cleanup_confirmed = turn_guard
            .cleanup_observed(Some(&mut native_context), |_, _, _| false)
            .await
            .is_some();
    }
    // Cancellation can win the select while the native input echoes are still
    // queued. Check the final transcript after draining through turn/completed.
    let strict_candidate = candidate
        && transcript.safe
        && input_echoes
            .as_ref()
            .is_none_or(|echoes| echoes.confirmed());
    let can_recover = strict_candidate && original;
    recovered &= can_recover;
    if let Some(timing) = timing {
        // Codex can reference a generate=false warmup via previous_response_id.
        // Its input is already in history. Only prior model items prove a rebuild.
        let state = if timing.reused_thread {
            "reused"
        } else if history.iter().any(|item| {
            item["role"] == "assistant"
                || item["type"].as_str().is_some_and(|kind| {
                    matches!(kind, "reasoning" | "compaction" | "context_compaction")
                        || kind.ends_with("_call")
                        || kind.ends_with("_call_output")
                })
        }) {
            "rebuilt"
        } else {
            "new"
        };
        let _ = timing
            .native_execution
            .set(crate::execution::NativeExecution {
                thread: state,
                reason: timing.native_reuse_reason,
                auto_compaction: native_context.checkpoint() != inherited_checkpoint,
                compaction_unfinished: native_context.unfinished(),
                rebuild: (state == "rebuilt").then(|| crate::execution::Rebuild {
                    history_items: history.len(),
                    injected_items: timing.injected_items,
                    has_audio: crate::media::history_has(history, "input_audio"),
                    has_images: crate::media::history_has(history, "input_image"),
                }),
            });
    }
    if !parked {
        rpc.clear_thread_tool_callbacks(&thread);
    }
    if cleanup_confirmed {
        let owner = turn_guard.disarm();
        if let Some(continuation) = reuse.as_mut().and_then(|r| r.continuation.as_mut()) {
            continuation.owner = owner;
        }
    }
    let mut summary = output.summary(&thread, &turn)?;
    summary.cleanup_confirmed = cleanup_confirmed;
    if parked {
        summary.native_status = Some("waiting_for_tool".into());
    }
    if (work.is_ok() || recovered)
        && let Some(reuse) = &mut reuse
    {
        // A confirmed interruption is still incomplete for delivery, usage
        // and accounting. Only its sealed transcript can be kept for matching.
        let interrupted = if clean_interrupt
            && strict_candidate
            && !cancel.is_cancelled()
            && let Some(control) = &request.control
        {
            control.confirmed_unsteered_interrupt().await
        } else {
            false
        };
        let additions = match &cache_history {
            CacheHistory::Original => Some([].as_slice()),
            CacheHistory::Uncertain if interrupted => Some([].as_slice()),
            CacheHistory::Appended(items)
                if turn_ended && !output.has_calls() && native_context.checkpoint().is_none() =>
            {
                Some(items.as_slice())
            }
            _ => None,
        };
        if (summary.outcome == "completed" || interrupted || recovered)
            && request.reuse_allowed
            && replayable
            && let Some(extra) = additions
            && (!output.has_calls() || parked)
            && native_context.reusable()
            && (crate::native_cache::enabled()
                || (request.tools.is_empty() && reuse::text_history(history)))
        {
            let mut session = reuse::Session::new(
                thread,
                directory.take().unwrap(),
                reuse.access,
                request,
                history.iter().chain(extra),
                output.items(),
            )?;
            session.use_responses_lite = reuse.defaults.use_responses_lite;
            session.default_effort = default_effort;
            session.default_summary = default_summary;
            session.default_service_tier = default_service_tier;
            session.native_checkpoint = native_context.checkpoint();
            // Recovery has already verified the input echoes and terminal.
            // Keep the original injection boundary and extend it only with
            // completed RPC items. Deltas never enter the wire ledger.
            if session.native_checkpoint.is_none()
                && (original || interrupted)
                && let Some(step) = transcript.wire_step
            {
                let events = turn_guard.events.as_mut().unwrap();
                let injected = events.take_injected_ids();
                if let Some(seen) = events.take_injection_observations() {
                    wire_prefix.observe_injection(seen);
                }
                if let Some(stamps) = events.take_injection_stamps() {
                    wire_prefix.injection_stamps = Some(std::sync::Arc::new(stamps));
                }
                wire_prefix.extend(
                    injected,
                    step,
                    history.len(),
                    reuse.defaults.openai_item_metadata && session.use_responses_lite,
                );
                session.wire = wire_prefix;
            }
            if recovered && initial_timeout {
                session.allow_timeout_retry();
            } else if interrupted || recovered {
                session.require_exact_continuation();
            }
            if let Some(continuation) = reuse.continuation.as_mut() {
                continuation.can_recover_disconnect = can_recover && cleanup_confirmed;
            }
            if parked {
                session.calls = callbacks;
            }
            *reuse.session = Some(session);
        }
    }
    if let Err(mut error) = work {
        if native_context.unfinished() && error.code == "UPSTREAM_CONTEXT_LENGTH_EXCEEDED" {
            error.message =
                "原生自动压缩期间上下文超限。请缩短历史或在新对话中继续，后续可让客户端提前压缩。"
                    .into();
        }
        let _ = send(&outgoing, output.failed(&error), &cancel).await;
        let cancelled = crate::execution::cancelled(&error.code);
        summary.outcome = if cancelled { "cancelled" } else { "failed" }.into();
        summary.error_code = Some(error.code);
        summary.error_message = Some(error.message);
        // Internal cleanup never acknowledges a user-issued interrupt. Keep
        // actual native completion separate from failed downstream delivery.
        summary.interrupt_acknowledged = false;
        if !recovered || initial_timeout {
            summary.native_status = Some(if cancelled { "interrupted" } else { "failed" }.into());
        }
        return Ok(summary);
    }
    let completed = output.completed()?;
    if let Err(error) = send(&outgoing, completed, &cancel).await {
        if let Some(reuse) = &mut reuse {
            if can_recover
                && request.client_disconnected()
                && crate::execution::cancelled(&error.code)
            {
                if let Some(session) = reuse.session.as_mut() {
                    session.require_exact_continuation();
                }
            } else {
                *reuse.session = None;
            }
        }
        if parked {
            summary.cleanup_confirmed = turn_guard.cleanup().await;
            rpc.clear_thread_tool_callbacks(&turn_guard.thread);
            if summary.cleanup_confirmed {
                let owner = turn_guard.disarm();
                if let Some(continuation) = reuse.as_mut().and_then(|r| r.continuation.as_mut()) {
                    continuation.owner = owner;
                }
            }
            // Cleanup may race natural completion; do not invent its status.
            summary.native_status = None;
        }
        summary.outcome = if crate::execution::cancelled(&error.code) {
            "cancelled"
        } else {
            "failed"
        }
        .into();
        summary.error_code = Some(error.code);
        summary.error_message = Some(error.message);
        return Ok(summary);
    }
    if parked {
        let continuation = reuse
            .as_mut()
            .and_then(|r| r.continuation.as_mut())
            .unwrap();
        continuation.waiting = Some(continuation::Waiting::new(turn_guard));
    }
    Ok(summary)
}

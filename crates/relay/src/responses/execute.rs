//! Native turn orchestration: prepare once, collect events, then settle ownership.
//! HTTP delivery and request leases remain in the Responses adapter.
use super::{
    Request, continuation,
    control::{CacheHistory, Steering},
    events, reuse, send,
};
use crate::{error::Result, provider::Provider, rpc::Rpc, streaming::StreamSummary};
use serde_json::Value;
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

mod prepare;
mod stream;
#[cfg(test)]
mod tests;

// The turn guard travels with its event receiver across tool waits. Dropping it
// retains process protection until interruption/cleanup has been attempted.
struct PreparedTurn {
    model_started_at: u64,
    guard: continuation::TurnGuard,
    directory: Option<PathBuf>,
    native_context: reuse::Context,
    tracker: Option<crate::profiles::resources::Tracker>,
    tool_echoes: HashSet<String>,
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
    timing: Option<&mut crate::execution::PreflightTiming>,
    mut reuse: Option<reuse::Reuse<'_>>,
) -> Result<StreamSummary> {
    let resolved = request.with_history(history)?;
    let request = &resolved;
    let mut prepared = prepare::prepare_turn(
        rpc, provider, cwd, request, history, &outgoing, &cancel, timing, &mut reuse,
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
        guard: mut turn_guard,
        mut directory,
        native_context,
        can_keep_tools,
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
    let parked = can_keep_tools
        && replayable
        && matches!(cache_history, CacheHistory::Original)
        && native_context.reusable()
        && !turn_ended
        && work.is_ok()
        && output.can_retain_tools()
        && !cancel.is_cancelled()
        && history.len() + output.items().len() <= 1024
        && continuation::calls_match(&callbacks, output.items());
    let strict_candidate = can_keep_tools
        && transcript.safe
        && request.client_session.is_some()
        && !request.scoped_fork
        && history.last().is_some_and(|item| {
            item["role"] == "user" && reuse::text_history(std::slice::from_ref(item))
        })
        && callbacks.is_empty()
        && !output.has_calls()
        && !output.has_pending_native_tools()
        && native_context.reusable()
        && native_context.checkpoint().is_none();
    let can_recover = strict_candidate && matches!(cache_history, CacheHistory::Original);
    let mut recovered = false;
    if !turn_ended
        && can_recover
        && request.client_disconnected()
        && work
            .as_ref()
            .is_err_and(|e| crate::execution::cancelled(&e.code))
    {
        let terminal = transcript
            .disconnect(&mut turn_guard, request, &mut output, tracker.as_ref())
            .await;
        cleanup_confirmed = terminal.is_some();
        recovered = match terminal {
            Some(continuation::Terminal::Interrupted) if !transcript.response_finished => {
                output.interrupted();
                true
            }
            Some(continuation::Terminal::Completed) => true,
            _ => false,
        } && output.validate_completed().is_ok();
    } else if !parked && !turn_ended && (output.has_calls() || work.is_err()) {
        cleanup_confirmed = turn_guard.cleanup().await;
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
            && history.len() + extra.len() + output.items().len() <= 1024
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
            if interrupted || recovered {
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
    if let Err(error) = work {
        let _ = send(&outgoing, output.failed(&error), &cancel).await;
        let cancelled = crate::execution::cancelled(&error.code);
        summary.outcome = if cancelled { "cancelled" } else { "failed" }.into();
        summary.error_code = Some(error.code);
        summary.error_message = Some(error.message);
        // Internal cleanup never acknowledges a user-issued interrupt. Keep
        // actual native completion separate from failed downstream delivery.
        summary.interrupt_acknowledged = false;
        if !recovered {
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

//! Validate the owned history and settings before starting or resuming a turn.
use super::super::{
    Request, compaction, continuation, invalid, native_compaction_requires_transport, reuse,
    service_tier,
};
use super::{PreparedTurn, input_echoes::InputEchoes, tool_echoes::ToolEchoes};
use crate::{
    error::{Error, Result},
    provider::Provider,
    rpc::{Rpc, TurnInput},
};
use serde_json::{Value, json};
use std::{borrow::Cow, path::Path};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

fn eligible_for_preconnect(request: &Request) -> bool {
    request.subagent_kind.is_none()
        && !request.scoped_fork
        && request.previous.is_none()
        && request.isolated_tools()
}

/// Only split off a losslessly representable *new* user message. Projected
/// video, client metadata, tool results and prior turns belong to history.
pub(super) fn take_user_turn<'a>(
    items: &mut Vec<Cow<'a, Value>>,
    last: Option<&Value>,
) -> Option<Vec<TurnInput<'a>>> {
    let Cow::Borrowed(message) = *items.last()? else {
        return None;
    };
    if !std::ptr::eq(message, last?)
        || message["type"] != "message"
        || message["role"] != "user"
        || message.as_object()?.len() != 3
    {
        return None;
    }
    let parts = message["content"].as_array()?;
    // Large historical items already have a chunked path with bounded echo
    // handling. Don't turn those into unbounded turn/start notifications.
    const MAX_INPUT: usize = crate::rpc::MAX_BYTES - 65536;
    let bytes = crate::media::json_size(message).ok()?;
    if bytes > MAX_INPUT {
        return None;
    }
    let mut remaining_chars = 1usize << 20; // app-server MAX_USER_INPUT_TEXT_CHARS
    let mut input = Vec::with_capacity(parts.len());
    for part in parts {
        let fields = part.as_object()?.len();
        input.push(match part["type"].as_str()? {
            "input_text" if fields == 2 => {
                let text = part["text"].as_str()?;
                remaining_chars = remaining_chars.checked_sub(text.chars().count())?;
                TurnInput::Text {
                    text: Cow::Borrowed(text),
                    text_elements: [],
                }
            }
            "input_image" if fields == 2 + usize::from(part.get("detail").is_some()) => {
                TurnInput::Image {
                    url: part["image_url"].as_str()?,
                    detail: part["detail"].as_str(),
                }
            }
            "input_audio" if fields == 2 => TurnInput::Audio {
                url: part["audio_url"].as_str()?,
            },
            _ => return None,
        });
    }
    // A blank turn can be interpreted as a request to continue without input.
    if input
        .iter()
        .all(|part| matches!(part, TurnInput::Text {text, ..} if text.trim().is_empty()))
    {
        return None;
    }
    // Native text parts add text_elements. Check the encoded input too when
    // that per-part overhead could push a segmented message over the limit.
    if bytes + parts.len() * r#","text_elements":[]"#.len() > MAX_INPUT
        && crate::media::json_size(&input).ok()? > MAX_INPUT
    {
        return None;
    }
    items.pop();
    Some(input)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn prepare_turn<'a>(
    rpc: &Rpc,
    provider: &Provider,
    cwd: &Path,
    request: &Request,
    ledger: reuse::History<'a>,
    outgoing: &mpsc::Sender<Value>,
    cancel: &CancellationToken,
    mut timing: Option<&mut crate::execution::PreflightTiming<'_>>,
    reuse: &mut Option<reuse::Reuse<'_>>,
    prefix: Option<&mut super::super::RebuildPrefix>,
) -> Result<PreparedTurn<'a>> {
    let history = ledger.items();
    if cancel.is_cancelled() {
        return Err(Error::new("REQUEST_CANCELLED", "请求已取消。"));
    }
    if request.compact {
        return Err(native_compaction_requires_transport());
    }
    tokio::select! {
        _ = cancel.cancelled() => return Err(Error::new("REQUEST_CANCELLED", "请求已取消。")),
        result = service_tier::verify(rpc, request, history) => result?,
    }
    rpc.enable_client_tools();
    let mut previous = reuse.as_mut().and_then(|reuse| reuse.session.take());
    let mut wire_prefix = previous
        .as_mut()
        .map(|s| std::mem::take(&mut s.wire))
        .unwrap_or_default();
    let tracker = reuse
        .as_ref()
        .and_then(|r| r.continuation.as_ref())
        .and_then(|c| c.tracker.clone());
    if let Some(control) = &request.control {
        control.set_tracker(tracker.clone());
    }
    let native_context = reuse::Context::new(
        previous
            .as_ref()
            .and_then(|session| session.native_checkpoint),
    );
    let mut default_effort = previous
        .as_ref()
        .filter(|session| !session.model_changed(request))
        .and_then(|session| session.default_effort.clone());
    let default_summary = previous
        .as_ref()
        .and_then(|session| session.default_summary.clone())
        .or_else(|| {
            reuse
                .as_ref()
                .and_then(|reuse| reuse.defaults.summary.clone())
        });
    let mut default_service_tier = previous
        .as_ref()
        .and_then(|session| session.default_service_tier.clone());
    let pending_update = previous
        .as_ref()
        .filter(|session| !session.calls.is_empty())
        .map(|session| session.pending_update(request))
        .transpose()?;
    let mut turn_params = json!({"input":[]});
    request.apply_turn(&mut turn_params);
    if let Some(previous) = &previous {
        if previous.model_changed(request) {
            turn_params["model"] = json!(request.model);
            wire_prefix.injected_effort = None;
        }
        previous.apply_turn_defaults(request, &mut turn_params);
    }
    let offset = match (&previous, &reuse) {
        (Some(previous), Some(reuse)) => ledger.continuation(reuse.access, request, previous)?,
        _ => None,
    };
    let replies = previous
        .as_ref()
        .filter(|s| !s.calls.is_empty())
        .and_then(|s| continuation::replies(request, s, history, offset?));
    let incoming = reuse
        .as_mut()
        .and_then(|r| r.continuation.as_mut())
        .and_then(|c| c.incoming.take());
    let mut input_echoes = previous
        .as_ref()
        .filter(|s| !s.calls.is_empty())
        .map(|session| {
            let results = offset
                .filter(|_| incoming.is_some())
                .and_then(|start| history.get(start..));
            let mut echoes = ToolEchoes::new(&session.calls, results);
            echoes.skip_repeated_catalogs(request);
            InputEchoes::Tools(echoes)
        });
    let can_keep_tools = crate::native_cache::enabled()
        && request.reuse_allowed
        && reuse.as_ref().is_some_and(|r| r.continuation.is_some());
    let (mut directory, retained_thread) = match (previous, offset) {
        (Some(previous), Some(_)) => (Some(previous.directory), Some(previous.thread)),
        (previous, _) => {
            if previous.is_some() {
                // Only an exact continuation can reuse a native thread. A shared
                // process selects that session before entering this function.
                return Err(Error::new("NATIVE_REUSE_MISMATCH", "原生对话缓存不匹配。"));
            }
            (None, None)
        }
    };
    // Validate provider policy on every route. Only new threads register tools.
    let dynamic = if retained_thread.is_none() {
        request.dynamic_tools()
    } else {
        Vec::new()
    };
    let mut params = crate::native_session::thread_params(provider, cwd, dynamic, None)?;
    let thread = if let Some(thread) = retained_thread {
        if let Some(timing) = &mut timing {
            timing.reused_thread = true;
        }
        thread
    } else {
        let lite = reuse
            .as_ref()
            .is_some_and(|r| r.defaults.use_responses_lite);
        request.apply_thread_for_model(&mut params, lite);
        if tracker.is_some() {
            params["config"]["thread_unload_delay_secs"] = json!(0);
        }
        if request.tool_choice != "none"
            && request
                .tools
                .iter()
                .any(|t| t["type"] == "image_generation")
        {
            params["config"]["features.image_generation"] = json!(true);
        }
        // Match only thread configuration on an empty, never-used slot. This
        // path is disjoint from continuation matching and input injection.
        let mut ready = None;
        if can_keep_tools
            && eligible_for_preconnect(request)
            && let (Some(tracker), Some(reuse)) = (&tracker, reuse.as_mut())
            && let Some(template) =
                crate::profiles::resources::Template::new(reuse.access, provider, &params)
        {
            ready = tracker.take_preconnected(&template);
            if let Some(continuation) = reuse.continuation.as_mut() {
                continuation.preconnect = Some(template);
            }
        }
        let started = if let Some((path, started)) = ready {
            directory = Some(path);
            if let Some(timing) = &mut timing {
                timing.preconnected = true;
            }
            started
        } else {
            if let Some(timing) = &mut timing {
                timing.mark("thread_parameters");
            }
            let admission = tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(Error::new("REQUEST_CANCELLED", "请求已取消。")),
                _ = outgoing.closed() => Err(Error::new("STREAM_CONSUMER_CLOSED", "客户端已断开。")),
                result = rpc.response_start() => result,
            };
            let start = match admission {
                Ok(start) => start,
                Err(error) => {
                    if !rpc.is_closed()
                        && let Some(c) = reuse.as_mut().and_then(|r| r.continuation.as_mut())
                    {
                        c.cancelled_before_start = true;
                    }
                    return Err(error);
                }
            };
            if let Some(timing) = &mut timing {
                timing.mark("thread_start_wait");
            }
            if reuse.is_some() {
                let path = tempfile::Builder::new()
                    .prefix("conversation-")
                    .tempdir_in(cwd)?
                    .keep();
                params["cwd"] = json!(path);
                directory = Some(path);
            }
            start.send(params).await?
        };
        crate::native_session::verify_policy(&started, provider)?;
        default_effort = started["reasoningEffort"].as_str().map(str::to_owned);
        default_service_tier = match started.get("serviceTier") {
            Some(Value::Null) => Some(None),
            Some(Value::String(tier)) => Some(Some(tier.clone())),
            _ => None,
        };
        started["thread"]["id"]
            .as_str()
            .ok_or_else(|| invalid("原生线程缺少标识。"))?
            .to_owned()
    };
    let mut notifications = incoming.is_none().then(|| rpc.subscribe_thread(&thread));
    let capture_prefix = can_keep_tools
        && request.client_session.is_some()
        && request.isolated_tools()
        && native_context.checkpoint().is_none()
        && prefix.is_none();
    if capture_prefix && let Some(events) = &mut notifications {
        events.capture_injected_ids();
    }
    if let Some(tracker) = &tracker {
        tracker.bind(&thread)?;
    }
    if let Some(timing) = &mut timing {
        timing.mark("thread_start");
    }
    let mut user_input = None;
    let (injection, resumed_waiting) = if let Some(mut waiting) = incoming {
        if waiting.guard.thread != thread {
            return Err(invalid("续聊线程不匹配。"));
        }
        let batch = replies.ok_or_else(|| invalid("工具结果与待处理回调不匹配。"))?;
        let injection = if batch.trailing.is_empty() {
            Default::default()
        } else {
            // Active-turn injection queues input for the step following the tool
            // results. Wait for its receipt before letting any callback unblock it.
            if !waiting.unchanged() {
                return Err(Error::new(
                    "NATIVE_TURN_UNAVAILABLE",
                    "原生待答轮次已结束或上下文已变化，未追加消息。",
                ));
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(Error::new("REQUEST_CANCELLED", "请求已取消。")),
                _ = outgoing.closed() => return Err(Error::new("STREAM_CONSUMER_CLOSED", "客户端已断开。")),
                result = compaction::inject(rpc, &thread, batch.trailing) => result?,
            }
        };
        (injection, Some((waiting, batch.answers)))
    } else {
        let mut items = if let Some(prefix) = prefix {
            let mut items = request.native_input(history, Some(prefix.cut));
            items.insert(0, Cow::Owned(prefix.item.take()));
            items
        } else {
            request.native_input(history, offset)
        };
        if request.has_new_input {
            user_input = take_user_turn(&mut items, history.last());
        }
        if capture_prefix
            && !items.is_empty()
            && crate::service_log::enabled(crate::service_log::Level::Info)
            && let (Some(events), Some(reuse)) = (&mut notifications, reuse.as_ref())
        {
            events.capture_injection_observations((&reuse.defaults).into());
        }
        // Subsequent turns can append user input or fulfill live callbacks,
        // but never replace this thread's original injected history.
        if capture_prefix && offset.is_none() {
            wire_prefix.injected_items = items.len();
            if reuse
                .as_ref()
                .is_some_and(|r| r.defaults.openai_item_metadata && r.defaults.use_responses_lite)
                && let Some(events) = &mut notifications
                && let Some(stamps) = crate::rpc::item_ids::InjectionStamps::missing(&items)
            {
                events.capture_injection_stamps(stamps);
            }
            wire_prefix.injected_effort = turn_params["effort"]
                .as_str()
                .filter(|effort| crate::responses::standard_effort(effort))
                .map(Into::into);
        }
        if user_input.is_some() {
            input_echoes = history.last().map(InputEchoes::User);
        }
        items.extend(
            rpc.location_search_item(&request.tools, request.tool_choice == "none")
                .map(std::borrow::Cow::Owned),
        );
        (compaction::inject(rpc, &thread, items).await?, None)
    };
    if let Some(timing) = &mut timing {
        timing.mark_history(injection.items, injection.batches, injection.rpc_time);
    }
    turn_params["threadId"] = json!(thread);
    if let Some(timing) = &mut timing {
        timing.mark("turn_parameters");
        timing.submitted(resumed_waiting.is_some());
    }
    let model_started_at = std::sync::atomic::AtomicU64::new(0);
    let resumed = resumed_waiting.is_some();
    let turn_guard = if let Some((mut waiting, replies)) = resumed_waiting {
        // Claiming only establishes ownership at that instant. Catalog discovery
        // and live settings can await while native completion/output is queued.
        if !waiting.unchanged() {
            return Err(Error::new(
                "NATIVE_TURN_UNAVAILABLE",
                "原生待答轮次已结束或上下文已变化，未提交工具结果。",
            ));
        }
        if let Some(control) = &request.control {
            control.activate(rpc, &thread, &waiting.guard.turn);
        }
        if let Some(mut update) =
            pending_update.filter(|value| value.as_object().is_some_and(|v| !v.is_empty()))
        {
            update["threadId"] = json!(thread);
            update["turnId"] = json!(waiting.guard.turn);
            // Admission, ownership and the entire result batch are validated
            // before changing the live turn, and before replying to any tool.
            let updated = tokio::select! {
                biased;
                _=cancel.cancelled()=>Err(Error::new("REQUEST_CANCELLED","请求已取消。")),
                _=outgoing.closed()=>Err(Error::new("STREAM_CONSUMER_CLOSED","客户端已断开。")),
                result=rpc.request("turn/settings/update", update)=>result,
            };
            let updated = updated.and_then(|value| {
                if value["status"] == "applied" {
                    Ok(())
                } else {
                    Err(Error::new(
                        "NATIVE_TURN_UNAVAILABLE",
                        "原生待答轮次未接受参数更新。",
                    ))
                }
            });
            if let Err(error) = updated {
                if let Some(control) = &request.control {
                    control.finish();
                }
                return Err(error);
            }
        }
        if !waiting.unchanged() {
            if let Some(control) = &request.control {
                control.finish();
            }
            return Err(Error::new(
                "NATIVE_TURN_UNAVAILABLE",
                "原生待答轮次已结束或上下文已变化，未提交工具结果。",
            ));
        }
        // Recheck after each capacity wait without consuming output produced by
        // earlier replies; collection owns those events once the batch is sent.
        for (id, result) in replies {
            let sent = tokio::select! {
                biased;
                _=cancel.cancelled()=>Err(Error::new("REQUEST_CANCELLED","请求已取消。")),
                _=outgoing.closed()=>Err(Error::new("STREAM_CONSUMER_CLOSED","客户端已断开。")),
                _=rpc.closed()=>Err(Error::new("RPC_CLOSED","原生连接已关闭。")),
                sent=rpc.answer_tool_checked(id,result, || {
                    if cancel.is_cancelled() {
                        Err(Error::new("REQUEST_CANCELLED", "请求已取消。"))
                    } else if outgoing.is_closed() {
                        Err(Error::new("STREAM_CONSUMER_CLOSED", "客户端已断开。"))
                    } else if rpc.is_closed() {
                        Err(Error::new("RPC_CLOSED", "原生连接已关闭。"))
                    } else if !waiting.submission_valid() {
                        Err(Error::new("NATIVE_TURN_UNAVAILABLE", "原生待答轮次已结束或上下文已变化，未提交剩余工具结果。"))
                    } else {
                        let _ = model_started_at.compare_exchange(0, crate::now_ms(), std::sync::atomic::Ordering::Relaxed, std::sync::atomic::Ordering::Relaxed);
                        Ok(())
                    }
                })=>sent,
            };
            if let Err(error) = sent {
                if let Some(control) = &request.control {
                    control.finish();
                }
                return Err(error);
            }
        }
        waiting.guard
    } else {
        let turn = rpc
            .start_responses_turn(turn_params, user_input, || {
                if cancel.is_cancelled() {
                    Err(Error::new("REQUEST_CANCELLED", "请求已取消。"))
                } else if outgoing.is_closed() {
                    Err(Error::new("STREAM_CONSUMER_CLOSED", "客户端已断开。"))
                } else {
                    // Repeated after automatic context injection, immediately
                    // before enqueueing the actual turn/start.
                    model_started_at.store(crate::now_ms(), std::sync::atomic::Ordering::Relaxed);
                    Ok(())
                }
            })
            .await?;
        let turn = turn["turn"]["id"]
            .as_str()
            .ok_or_else(|| invalid("原生轮次缺少标识。"))?
            .to_owned();
        continuation::TurnGuard::new(
            rpc.clone(),
            thread.clone(),
            turn,
            notifications.unwrap(),
            reuse
                .as_mut()
                .and_then(|r| r.continuation.as_mut())
                .and_then(|c| c.owner.take()),
        )
    };
    if let Some(timing) = &timing
        && !resumed
    {
        timing.acknowledged();
    }
    let turn = turn_guard.turn.clone();
    if let Some(control) = &request.control {
        control.activate(rpc, &thread, &turn);
    }
    Ok(PreparedTurn {
        wire_prefix,
        model_started_at: model_started_at.load(std::sync::atomic::Ordering::Relaxed),
        guard: turn_guard,
        directory,
        native_context,
        tracker,
        input_echoes,
        can_keep_tools,
        default_effort,
        default_summary,
        default_service_tier,
    })
}

#[cfg(test)]
#[test]
fn preconnect_requires_independent_fixed_catalogs() {
    let mut request = Request::parse(json!({"model":"m","input":"hello"})).unwrap();
    assert!(eligible_for_preconnect(&request));
    request.previous = Some("resp_1".into());
    assert!(!eligible_for_preconnect(&request));
    request.previous = None;
    request.subagent_kind = Some("review".into());
    assert!(!eligible_for_preconnect(&request));
    request.subagent_kind = None;
    request.scoped_fork = true;
    assert!(!eligible_for_preconnect(&request));
    let tool = json!({"type":"function","name":"echo","parameters":{"type":"object"}});
    let fixed = Request::parse(json!({"model":"m","input":"hello","tools":[tool]})).unwrap();
    assert!(eligible_for_preconnect(&fixed));
    let search =
        Request::parse(json!({"model":"m","input":"hello","tools":[{"type":"web_search"}]}))
            .unwrap();
    assert!(!eligible_for_preconnect(&search));
}

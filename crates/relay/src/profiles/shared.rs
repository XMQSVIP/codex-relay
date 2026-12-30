//! Account-scoped app-server hosts with independent, concurrently running threads.
use super::{Profiles, warm};
use crate::{
    backend::Backend,
    error::Error,
    execution::{ExecutionOutcome, PreflightTiming, RequestContext},
    inference::RequestJob,
    operations::Operations,
    responses::{self, Request, reuse::Reuse},
};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[cfg(test)]
mod tests;

impl Profiles {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn shared_response(
        &self,
        job: &RequestJob,
        ops: &Operations,
        request: &Request,
        history: &[Value],
        outgoing: tokio::sync::mpsc::Sender<Value>,
        cancel: CancellationToken,
        context: &RequestContext,
    ) -> ExecutionOutcome {
        let mut timing = PreflightTiming::new(context);
        timing.native_identity_issue = request.identity_issue;
        timing.scoped_fork = request.scoped_fork;
        let model = async {
            let installation = crate::installation::read_for_reuse().await?;
            let features = request.required_features(history)?;
            ops.check_capability_generation(job.account, &installation.app_server_sha256, &features)?;
            let source = self.source(job.account).await?;
            let oauth = source == "isolated";
            let siwc = if source == "siwc" {
                use crate::operations::Feature::{AudioInput, ImageGeneration};
                if features.iter().any(|f| matches!(f, AudioInput | ImageGeneration))
                    || request.tools.iter().any(|t| t["type"] == "tool_search")
                {
                    return Err(super::siwc::unsupported());
                }
                Some(self.siwc_access(job.account).await?)
            } else {
                None
            };
            let proxy = self.account_proxy(job.account);
            let location = if let Some(settings) = &self.proxy_settings {
                tokio::select! {
                    _ = cancel.cancelled() => return Err(cancelled()),
                    location = settings.resolve_location(job.account, false) => location,
                }
            } else {
                None
            };
            let images = request.tool_choice != "none"
                && request
                    .tools
                    .iter()
                    .any(|t| t["type"] == "image_generation");
            let key_for = |installation: &crate::installation::Installation| {
                let key = warm::response_key(installation, &proxy, images, &job.model, oauth, location.as_ref())?;
                super::siwc::Access::key(siwc.as_ref(), key)
            };
            let current_key = key_for(&installation)?;
            let mut plan = responses::ReservationPlan::new(&job.access, request, history);
            let bytes = if crate::native_cache::enabled() {
                plan.bytes(None, None)?
            } else {
                crate::media::json_size(history)?
            };
            let home = self.home(job.account);
            let workspace = self.root.join(job.account.to_string()).join("workspace");
            timing.mark("request_setup");
            // Retry preparation only; never replay an admitted native turn.
            for attempt in 0..2 {
                request.native_observation.check()?;
                let backends: Vec<_> = self
                    .runtime_clients
                    .lock()
                    .unwrap()
                    .get(&job.account)
                    .into_iter()
                    .flatten()
                    .filter_map(std::sync::Weak::upgrade)
                    .collect();
                let mut matches = std::collections::HashMap::new();
                let matcher = &mut plan.matcher;
                let retained = if crate::native_cache::enabled() {
                    self.continuations
                        .find(job.account, matcher, |backend, saved| {
                            let old = &backend.installation;
                            // Only a matching, still-owned tool reply may finish on an
                            // older generation. Recompute every other startup setting.
                            Ok(*saved == current_key || (
                                old.manually_configured == installation.manually_configured
                                && (!old.manually_configured || old.app_server_executable == installation.app_server_executable)
                                && *saved == key_for(old)?
                            ))
                        })?
                } else {
                    None
                };
                let key = retained.as_ref().map_or(current_key, |e| e.key);
                for backend in backends {
                    let mut sessions = backend
                        .response_worker
                        .lock()
                        .unwrap()
                        .as_ref()
                        .map(|state| state.sessions.clone())
                        .unwrap_or_default();
                    sessions.retain(|s| s.compatible_defaults(request, |m| backend.response_defaults(m)));
                    matches.insert(backend.pid, matcher.matching_sessions(sessions)?);
                }
                timing.native_reuse_reason = matcher.reason();
                timing.mark("session_match");
                let preparation = tokio::select! {
                    _ = cancel.cancelled() => return Err(cancelled()),
                    gate = self.response_preparation(job.account) => gate,
                };
                timing.mark("account_preparation_wait");
                let offers = if crate::native_cache::enabled() {
                    Some(
                        self.resource_offers(
                            job.account,
                            &key,
                            &mut plan,
                            &matches,
                            retained.as_ref().map(|e| (e.pid, &e.session)),
                        )
                        .await?,
                    )
                } else {
                    None
                };
                let (slot, mut worker) = tokio::select! {
                    _ = cancel.cancelled() => return Err(cancelled()),
                    selected = self.shared_response_slot(job.account, ops.account_concurrency(job.account)?, &key, bytes, offers.as_ref(), &installation, |backend| {
                        let state = backend.response_worker.lock().unwrap();
                        Ok(retained.as_ref().is_some_and(|e|e.pid==backend.pid) || matches.get(&backend.pid).is_some_and(|matched|
                            state.as_ref().unwrap().sessions.iter().any(|session| matched.contains(session))))
                    }) => selected?,
                };
                timing.mark("slot_selection");
                let reused = if let Some(backend) = worker.as_ref() {
                    let compatible = backend
                        .response_worker
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|state| {
                            if let Some(offer) = offers.as_ref().and_then(|o| o.get(&backend.pid)) {
                                state.accepts_plan(&key, offer.thread.as_deref(), offer.bytes)
                            } else {
                                state.accepts(&key, bytes)
                                    || ((retained.as_ref().is_some_and(|e| e.pid == backend.pid)
                                        || matches.get(&backend.pid).is_some_and(|matched| {
                                            state
                                                .sessions
                                                .iter()
                                                .any(|session| matched.contains(session))
                                        }))
                                        && state.accepts_continuation(&key, bytes))
                            }
                        });
                    compatible && backend.alive().await
                } else {
                    false
                };
                if key != current_key && (!reused || !retained.as_ref().is_some_and(|entry|
                    worker.as_ref().is_some_and(|host| host.pid == entry.pid))) {
                    // The original turn expired during selection. Never start a
                    // different process under the old identity or replay its turn.
                    return Err(cancelled());
                }
                crate::installation::check_worker(&installation,
                    worker.as_ref().filter(|_| reused).map(|b| &b.installation))?;
                if !reused {
                    if let Some(backend) = worker.as_ref() {
                        crate::installation::check_replacement(&installation).await?;
                        if let Some(state) = backend.response_worker.lock().unwrap().as_ref() {
                            for token in state.retained.values() {
                                token.cancel();
                            }
                        }
                        backend.stop().await?;
                    }
                    *worker = None;
                    if cancel.is_cancelled() {
                        return Err(cancelled());
                    }
                    let directory = tempfile::Builder::new()
                        .prefix("worker-")
                        .tempdir_in(&workspace)?;
                    let backend = Arc::new(if let Some(access) = &siwc {
                        Backend::start_siwc(&installation, directory.path(), &proxy, access, Some(&job.model)).await?
                    } else {
                        Backend::start_response_with_proxy(
                            &installation,
                            directory.path(),
                            if oauth { Some(&home) } else { None },
                            images,
                            &proxy,
                            &job.model,
                        )
                        .await?
                    });
                    let mut state = warm::Worker::new(key, directory);
                    state.shared = true;
                    state.managed_contexts = true;
                    state.idle();
                    *backend.response_worker.lock().unwrap() = Some(state);
                    self.track_client(job.account, &backend);
                    *worker = Some(backend.clone());
                    warm::reap_when_idle(&slot, &backend);
                }
                let backend = worker.as_ref().unwrap().clone();
                // All models in this process use the sanitized startup catalog.
                // Never let an unknown model fall back to native host tools.
                if !backend.supports_response_model(&job.model) {
                    crate::installation::check_worker(&installation, None)?;
                    warm::retire(&slot, &backend);
                    drop(worker);
                    if attempt == 0 {
                        continue;
                    }
                    return Err(Error::new(
                        "NATIVE_CATALOG_CHANGED",
                        "当前原生进程目录不包含请求模型，请刷新模型目录后重试。",
                    ));
                }
                backend.rpc.set_location(location.clone());
                let cwd = backend
                    .response_worker
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .directory
                    .path()
                    .to_path_buf();
                // Reserve a session and native-context budget while selection is exclusive.
                // Full session equality protects against snapshots consumed/extended by siblings.
                let mut session = {
                    let mut state = backend.response_worker.lock().unwrap();
                    let state = state.as_mut().unwrap();
                    let matched = state.sessions.iter().position(|session| {
                        matches
                            .get(&backend.pid)
                            .is_some_and(|matched| matched.contains(session))
                    });
                    let session = matched.map(|index| state.sessions.swap_remove(index));
                    if !crate::native_cache::enabled() {
                        if session.is_none() && !retained.as_ref().is_some_and(|e| e.pid == backend.pid) {
                            state.threads += 1;
                        }
                        state.context_bytes = state.context_bytes.saturating_add(bytes);
                    }
                    session
                };
                let identity = if crate::native_cache::enabled() && request.reuse_allowed {
                    request.client_session.map(|id| {
                        warm::digest(&json!({
                            "identity": id,
                            "key": job.access.key_id,
                            "model": job.model,
                            "account": job.account,
                            "route": job.provider.route_identity(),
                        }))
                    }).transpose()?
                } else {
                    None
                };
                let mut reservation = if crate::native_cache::enabled() {
                    let previous = session.as_ref().or_else(|| {
                        retained
                            .as_ref()
                            .filter(|e| e.pid == backend.pid)
                            .map(|e| &e.session)
                    });
                    let bytes = plan.bytes(Some(&backend.rpc), previous)?;
                    if previous.is_none() && let Some(reason) = self.continuations.close_reason(|| {
                        plan.matcher.closed_tool_key(job.account, &job.provider)
                    }) {
                        timing.native_reuse_reason = reason;
                    }
                    let mut state = backend.response_worker.lock().unwrap();
                    let state = state.as_mut().unwrap();
                    let token = state.resources
                        .reserve(previous.map(|s| s.thread.as_str()), bytes, identity)?;
                    if let Some(id) = identity {
                        timing.native_reuse_reason = state.take_close_reason(
                            id, previous.is_some(), timing.native_reuse_reason,
                        );
                    }
                    Some(super::resources::Reservation {
                        tracker: super::resources::Tracker {
                            backend: Arc::downgrade(&backend),
                            token,
                        },
                        slot: slot.clone(),
                        finished: false,
                    })
                } else {
                    None
                };
                // Acquire lifecycle protection before releasing the slot. Network/disk
                // preparation then overlaps with siblings without permitting teardown.
                let mut activity = Some(backend.response_activity.clone().read_owned().await);
                self.pin_response(job.account, &backend);
                drop(worker);
                drop(preparation);
                timing.reused_process = reused;
                timing.native_process_id = Some(backend.pid);
                timing.cached_catalog = backend.uses_cached_catalog();
                timing.mark("native_worker");
                let prepared = self.prepare_shared_route(job, ops, &backend, &cwd, oauth);
                let prepared = tokio::select! {
                    _ = cancel.cancelled() => Err(cancelled()),
                    result = prepared => result,
                };
                let (provider, credential, defaults) = match prepared {
                    Ok(value) => value,
                    Err(error) => {
                        warm::retire(&slot, &backend);
                        drop(activity);
                        if attempt == 0
                            && matches!(
                                error.code.as_str(),
                                "NATIVE_CONFIG_CHANGED" | "NATIVE_WORKER_RETIRED"
                            )
                        {
                            continue;
                        }
                        return Err(error);
                    }
                };
                timing.mark("account_and_route");
                let mut continuation = responses::continuation::Continuation {
                    tracker: reservation.as_ref().map(|r| r.tracker.clone()),
                    ..Default::default()
                };
                let mut _claim = None;
                if let Some(entry) = retained.filter(|e| e.pid == backend.pid) {
                    if let Some((waiting, claim)) = self.continuations.claim(&entry)? {
                        session = Some(entry.session.clone());
                        continuation.incoming = Some(waiting);
                        _claim = Some(claim);
                    } else {
                        if crate::native_cache::enabled() {
                            drop(reservation);
                            drop(activity);
                            if attempt == 0 {
                                continue;
                            }
                            return Err(cancelled());
                        }
                        // Expired after selection. Reserve a fresh thread only if this
                        // generation still has room; this is preparation, not a replay.
                        let mut state = backend.response_worker.lock().unwrap();
                        let state = state.as_mut().unwrap();
                        if state.threads >= warm::MAX_THREADS {
                            return Err(Error::new(
                                "CONCURRENCY_LIMIT",
                                "原生会话已过期，执行器正在轮换。",
                            ));
                        }
                        state.threads += 1;
                    }
                }
                if crate::native_cache::enabled() {
                    continuation.owner = Some(warm::Activity {
                        backend: backend.clone(),
                        slot: slot.clone(),
                        _guard: activity.take().unwrap(),
                    });
                }
                if continuation.incoming.is_some() {
                    job.revalidate(ops)?;
                    let route = warm::digest(&job.provider.route_identity())?;
                    if !backend
                        .response_worker
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|state| {
                            !state.retired && state.key == key && state.route == Some(route)
                        })
                    {
                        return Err(Error::new(
                            "NATIVE_WORKER_RETIRED",
                            "原生续接执行器已变化，请使用完整历史重新请求。",
                        ));
                    }
                }
                let quota_identity = credential
                    .as_ref()
                    .map(|c| crate::operations::quota::identity(job.account, Some(c)))
                    .or_else(|| {
                        provider
                            .auth
                            .starts_with(crate::oauth::AUTH)
                            .then(|| ops.quota_identity(job.account, &job.provider))
                    });
                let mut quota_events = backend.rpc.subscribe_quota();
                let mut quota_open = true;
                let mut prefix_summary = None;
                let mut result = {
                    let work = async {
                        // The existing activity lease protects HTTP authentication.
                        // Never compact the prefix of a live thread or tool callback.
                        let prefix = if session.is_none()
                            && continuation.incoming.is_none()
                            && continuation.owner.is_some()
                            && !provider.is_siwc()
                            && let Some(cut) = request.rebuild_cut(history, &defaults)
                        {
                            let auth = super::standalone::HttpAuth {
                                backend: backend.clone(),
                                cwd: cwd.clone(),
                                oauth,
                                proxy: proxy.clone(),
                                activity: None,
                            };
                            let result = self.compact_rebuild_prefix(
                                job, ops, request, history, cut, defaults.use_responses_lite,
                                auth, location.as_ref(), &cancel, &mut prefix_summary,
                            ).await;
                            if result.is_err() {
                                continuation.cancelled_before_start = true;
                            }
                            timing.mark("http_prefix_compaction");
                            result?
                        } else {
                            None
                        };
                        responses::run_with_history(
                            &backend.rpc,
                            &provider,
                            &cwd,
                            request,
                            plan.matcher.into_history(),
                            outgoing.clone(),
                            cancel.clone(),
                            Some(&mut timing),
                            Some(Reuse {
                                access: &job.access,
                                session: &mut session,
                                defaults,
                                continuation: if crate::native_cache::enabled() {
                                    Some(&mut continuation)
                                } else {
                                    None
                                },
                            }),
                            prefix,
                        ).await
                    };
                    tokio::pin!(work);
                    loop {
                        tokio::select! {
                            result = &mut work => break result,
                            event = quota_events.recv(), if quota_open => match event {
                                Ok(event) if event.claim() => {
                                    if provider.is_siwc() {
                                        super::siwc::quota::observe_notification(ops, job.account, &job.provider, &event.message["params"]);
                                    } else if let Some(identity) = &quota_identity {
                                        let _ = ops.publish_quota_reading(job.account, &job.provider, identity.clone(),
                                            crate::operations::quota::normalize_reading(&event.message["params"], false));
                                    }
                                },
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => quota_open = false,
                                _ => {},
                            },
                        }
                    }
                };
                // An unconfirmed cleanup poisons this generation, but existing
                // sibling turns finish before its process tree is reclaimed.
                let parked = continuation.waiting.is_some()
                    && result.as_ref().is_ok_and(|s| s.outcome == "completed")
                    && !cancel.is_cancelled();
                let mut clean = result.as_ref().is_ok_and(|s| s.cleanup_confirmed);
                if !parked {
                    clean = cleanup_unretained_waiting(&mut continuation, &mut result).await;
                }
                if parked {
                    if let (Some(waiting), Some(session)) = (continuation.waiting.take(), session.take()) {
                        self.retain_tools(
                            job.account,
                            job.access.clone(),
                            job.provider.clone(),
                            job.model.clone(),
                            key,
                            session,
                            waiting,
                            &context.native_handoff,
                        )?;
                        // An owned waiting turn is a distinct successful handoff, not a completed native turn.
                        clean = true;
                    }
                }
                // Decide retention once, before returning the resource to the
                // idle pool. A cancelled delivery never advances its success age.
                let cancelled_delivery = cancel.is_cancelled();
                if cancelled_delivery {
                    if clean && !parked && continuation.can_recover_disconnect
                        && request.client_disconnected() && job.revalidate(ops).is_ok()
                        && !backend.rpc.is_closed()
                    {
                        if let Some(candidate) = session.as_mut() {
                            candidate.require_exact_continuation();
                        }
                    } else {
                        session = None;
                    }
                }
                if let Some(reservation) = reservation.as_mut() {
                    let successful =
                        result.as_ref().is_ok_and(|s| s.outcome == "completed") && !cancelled_delivery;
                    let keep = backend
                        .response_worker
                        .lock()
                        .unwrap()
                        .as_mut()
                        .unwrap()
                        .resources
                        .finish(
                            reservation.tracker.token,
                            successful,
                            parked,
                            session.is_some() || parked,
                        );
                    if !keep {
                        session = None;
                    }
                    if !parked && session.is_none() {
                        if let Ok(summary) = &result {
                            clean &=
                                super::resources::close_context(&backend, &slot, &summary.thread_id).await;
                            if clean
                                && let Some(id) = identity
                                && let Some(state) = backend.response_worker.lock().unwrap().as_mut()
                            {
                                if summary.error_code.as_deref() == Some("UPSTREAM_TIMEOUT") {
                                    state.record_close(id, warm::CloseReason::Timeout);
                                } else if summary.interrupt_acknowledged || request.client_disconnected() {
                                    state.record_close(id, warm::CloseReason::Interrupted);
                                }
                            }
                        } else if continuation.cancelled_before_start {
                            // No directory or native thread was created. Do not retire
                            // the host (or its unrelated tool waits) for this caller.
                            clean = backend.response_worker.lock().unwrap().as_mut().unwrap()
                                .resources.release_unstarted(reservation.tracker.token);
                        } else {
                            clean = false;
                        }
                    }
                    reservation.finished = clean;
                } else if session.is_none() && !parked {
                    if let Ok(summary) = &result {
                        let _ = backend
                            .rpc
                            .request("thread/unsubscribe", json!({"threadId":summary.thread_id}))
                            .await;
                    }
                }
                let (poisoned, full) = {
                    let mut state = backend.response_worker.lock().unwrap();
                    let state = state.as_mut().unwrap();
                    if clean && !state.retired && let Some(session) = session
                    {
                        state.sessions.push(session);
                    }
                    state.idle();
                    state.retired |= !clean;
                    (
                        state.retired,
                        if crate::native_cache::enabled() {
                            state.resources.retire()
                        } else {
                            state.threads >= warm::MAX_THREADS
                                || state.context_bytes >= warm::MAX_CONTEXT_BYTES
                        },
                    )
                };
                if crate::native_cache::enabled() && clean {
                    self.trim_contexts(job.account, &slot, &backend).await?;
                }
                if clean && !full && !poisoned && !cancel.is_cancelled()
                    && result.as_ref().is_ok_and(|s| s.outcome == "completed")
                    && let Some(template) = continuation.preconnect.take()
                    && job.revalidate(ops).is_ok()
                {
                    self.preconnect(job.account, &slot, &backend, template);
                }
                if oauth && let Ok(summary) = &result && summary.outcome == "completed" {
                    request.record_native_parent(&backend, summary);
                }
                drop(activity);
                if poisoned {
                    warm::retire(&slot, &backend);
                } else if full {
                    warm::recycle_after_activity(&slot, &backend);
                }
                if backend.uses_cached_catalog()
                    && !cancel.is_cancelled()
                    && result.as_ref().is_ok_and(|s| s.outcome == "completed")
                    && let Some(credential) = credential
                {
                    self.catalog_refresh
                        .schedule(job.account, &home, &workspace, credential, proxy.clone())
                        .await;
                }
                // A known HTTP charge survives rejection or cancellation before
                // native generation produces its own accounting summary.
                if let Err(error) = &result && let Some(mut summary) = prefix_summary {
                    summary.outcome = if crate::execution::cancelled(&error.code) { "cancelled" } else { "failed" }.into();
                    summary.error_code = Some(error.code.clone());
                    summary.error_message = Some(error.message.clone());
                    summary.item_ids.clear();
                    summary.cleanup_confirmed = clean;
                    return Ok(summary);
                }
                return result;
            }
            unreachable!("bounded preparation retry")
        }.await;
        ops.record_native_health(job.account, &model);
        ExecutionOutcome {
            model,
            cleanup_error: None,
        }
    }
    // Called only after selection/preparation locks have been released. The caller
    // holds Activity across these RPCs and decides whether preparation may retry.
    async fn prepare_shared_route(
        &self,
        job: &RequestJob,
        ops: &Operations,
        backend: &Backend,
        cwd: &std::path::Path,
        oauth: bool,
    ) -> crate::error::Result<(
        crate::provider::Provider,
        Option<crate::oauth::Credential>,
        crate::native_catalog::ResponseDefaults,
    )> {
        let (mut provider, credential, config) = self
            .read_route_with_config(
                job.account,
                backend,
                cwd,
                if oauth {
                    Some(&job.provider.model)
                } else {
                    None
                },
            )
            .await?;
        job.check_route(ops, &provider, &job.model)?;
        provider.model.clone_from(&job.model);
        let defaults = backend.response_defaults(&job.model).with_config(&config);
        let config = warm::inference_config_digest(&config)?;
        let route = warm::digest(&job.provider.route_identity())?;
        let mut state = backend.response_worker.lock().unwrap();
        let state = state.as_mut().unwrap();
        if state.retired {
            return Err(Error::new(
                "NATIVE_WORKER_RETIRED",
                "原生进程正在回收，重新准备实例。",
            ));
        }
        if state.config.is_some_and(|old| old != config)
            || state.route.is_some_and(|old| old != route)
        {
            return Err(Error::new(
                "NATIVE_CONFIG_CHANGED",
                "原生配置已变化，重新准备实例。",
            ));
        }
        state.config = Some(config);
        state.route = Some(route);
        Ok::<_, Error>((provider, credential, defaults))
    }
}

fn cancelled() -> Error {
    Error::new("REQUEST_CANCELLED", "请求已取消。")
}

// Cancellation can arrive after run_profiled produces a live tool wait but
// before this layer commits its handoff. Stop that turn before closing its
// context or judging the shared host's cleanup state.
async fn cleanup_unretained_waiting(
    continuation: &mut responses::continuation::Continuation,
    result: &mut crate::error::Result<crate::streaming::StreamSummary>,
) -> bool {
    let Some(mut waiting) = continuation.waiting.take() else {
        return result.as_ref().is_ok_and(|s| s.cleanup_confirmed);
    };
    let clean = waiting.cleanup().await;
    waiting
        .guard
        .rpc
        .clear_thread_tool_callbacks(&waiting.guard.thread);
    if clean {
        continuation.owner = waiting.guard.disarm();
    }
    if let Ok(summary) = result {
        summary.cleanup_confirmed = clean;
        // Natural completion can race the interrupt; do not retain a waiting
        // status or guess which terminal status the native turn reported.
        summary.native_status = None;
    }
    clean
}

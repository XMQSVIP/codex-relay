//! Responses/native session execution, warm-worker reuse.

use super::oauth::official;
use super::{Profiles, warm};
use crate::{backend::Backend, error::Error, installation};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

enum NativeInput<'a> {
    Response {
        request: &'a crate::responses::Request,
        history: &'a [Value],
        outgoing: tokio::sync::mpsc::Sender<Value>,
    },
    Session {
        start: Value,
        incoming: &'a mut tokio::sync::mpsc::Receiver<Value>,
        outgoing: tokio::sync::mpsc::Sender<Value>,
    },
}

impl Profiles {
    #[allow(clippy::too_many_arguments)]
    pub async fn direct_response(
        &self,
        job: &crate::inference::RequestJob,
        ops: &crate::operations::Operations,
        request: &crate::responses::Request,
        history: &[Value],
        outgoing: tokio::sync::mpsc::Sender<Value>,
        cancel: CancellationToken,
        context: &crate::execution::RequestContext,
    ) -> crate::execution::ExecutionOutcome {
        if job.provider.execution == crate::provider::Execution::ApiKey {
            return crate::execution::ExecutionOutcome::failed(Error::new(
                "INVALID_INPUT",
                "API Key 账户须通过直连接口执行。",
            ));
        }
        if request.is_composer_prediction() {
            return official::prediction::execute(
                self, job, ops, request, history, outgoing, cancel,
            )
            .await;
        }
        if !request.compact {
            match official::selected(self, job, ops, request, history).await {
                Ok(Some(settings)) => {
                    return official::execute(
                        self, job, ops, request, history, outgoing, cancel, settings,
                    )
                    .await;
                }
                Err(error) => return crate::execution::ExecutionOutcome::failed(error),
                Ok(None) => {}
            }
            return self
                .shared_response(job, ops, request, history, outgoing, cancel, context)
                .await;
        }
        self.execute_direct(
            job,
            ops,
            NativeInput::Response {
                request,
                history,
                outgoing,
            },
            cancel,
            Some(context),
        )
        .await
    }
    #[allow(clippy::too_many_arguments)]
    pub async fn direct_session(
        &self,
        job: &crate::inference::RequestJob,
        ops: &crate::operations::Operations,
        start: Value,
        incoming: &mut tokio::sync::mpsc::Receiver<Value>,
        outgoing: tokio::sync::mpsc::Sender<Value>,
        cancel: CancellationToken,
    ) -> crate::execution::ExecutionOutcome {
        if self.official_settings(job.account).is_some() {
            return crate::execution::ExecutionOutcome::failed(Error::new(
                "ENDPOINT_NOT_SUPPORTED",
                "B 方案不提供原生 RPC 会话，请使用 /v1/responses。",
            ));
        }
        self.execute_direct(
            job,
            ops,
            NativeInput::Session {
                start,
                incoming,
                outgoing,
            },
            cancel,
            None,
        )
        .await
    }
    async fn execute_direct(
        &self,
        job: &crate::inference::RequestJob,
        ops: &crate::operations::Operations,
        input: NativeInput<'_>,
        cancel: CancellationToken,
        context: Option<&crate::execution::RequestContext>,
    ) -> crate::execution::ExecutionOutcome {
        let mut cleanup_error = None;
        let mut timing = context.map(crate::execution::PreflightTiming::new);
        let compact_request = matches!(&input,NativeInput::Response{request,..} if request.compact);
        if compact_request {
            if let NativeInput::Response {
                request,
                history,
                outgoing,
            } = input
            {
                return self
                    .compaction_request(job, ops, request, history, outgoing, cancel, context)
                    .await;
            }
        }
        if job.provider.is_siwc() {
            return crate::execution::ExecutionOutcome::failed(super::siwc::unsupported());
        }
        let model = async {
            let installation = installation::read_with_refresh().await?;
            let oauth = self.is_oauth(job.account).await?;
            let (slot, mut worker) = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(Error::new("REQUEST_CANCELLED", "请求已取消。")),
                claimed = self.response_slot(job.account, ops.account_concurrency(job.account)?, |backend| {
                let state = backend.response_worker.lock().unwrap();
                match (state.as_ref().and_then(|state| state.session.as_ref()), &input) {
                    (Some(session), NativeInput::Response { request, history, .. }) =>
                        Ok(session.continuation(&job.access, request, history)?.is_some()),
                    _ => Ok(false),
                }
                }) => claimed?,
            };
            if cancel.is_cancelled() { return Err(Error::new("REQUEST_CANCELLED", "请求已取消。")); }
            if let Some(timing) = &mut timing { timing.mark("ingress_queue_and_slot"); }
            // Prepared metadata only: full validation stays in setup/diagnostics.
            let features = match &input {
                NativeInput::Response {request, history, ..} => request.required_features(history)?,
                NativeInput::Session {start, ..} => crate::native_session::required_features(start)?,
            };
            ops.check_capability_generation(job.account, &installation.app_server_sha256, &features)?;
            let http = matches!(&input, NativeInput::Response {..});
            let images=features.contains(&crate::operations::Feature::ImageGeneration);
            let proxy = self.account_proxy(job.account);
            let location = if let Some(settings) = &self.proxy_settings {
                tokio::select! {
                    _ = cancel.cancelled() => return Err(Error::new("REQUEST_CANCELLED", "请求已取消。")),
                    location = settings.resolve_location(job.account, false) => location,
                }
            } else { None };
            let key = warm::digest(&json!({"installation":installation,"proxy":proxy,
                "images":images,"model":job.model,"oauth":oauth,"location":location}))?;
            let workspace = self.root.join(job.account.to_string()).join("workspace");
            let home = self.home(job.account);
            let mut input = Some(input);
            // Only setup may retry. Never replay an inference after turn/start.
            for attempt in 0..2 {
                let mut reuse = false;
                if let Some(backend) = worker.as_ref() {
                    let matches = {
                        let state = backend.response_worker.lock().unwrap();
                        match (state.as_ref(), input.as_ref()) {
                            (Some(state), Some(NativeInput::Response {request, history, ..})) if state.matches(&key) =>
                                match &state.session {
                                    Some(session) => session.continuation(&job.access, request, history)?.is_some(),
                                    None => false,
                                },
                            _ => false,
                        }
                    };
                    reuse = matches && backend.alive().await;
                    if !reuse {
                        installation::check_replacement(&installation).await?;
                        warm::stop_owned(&mut worker).await?;
                    }
                }
                let (backend, mut state) = if reuse {
                    let backend = worker.as_ref().unwrap().clone();
                    let state = backend.response_worker.lock().unwrap().take().unwrap();
                    (backend, state)
                } else {
                    let directory = tempfile::Builder::new().prefix("worker-").tempdir_in(&workspace)?;
                    let backend = Arc::new(Backend::start_response_with_proxy(&installation,
                        directory.path(), if oauth {Some(&home)} else {None}, images, &proxy, &job.model).await?);
                    (backend, warm::Worker::new(key, directory))
                };
                backend.rpc.set_location(location.clone());
                self.track_client(job.account, &backend);
        *worker = Some(backend.clone());
                if let Some(timing) = &mut timing {
                    timing.reused_process = reuse;
                    timing.native_process_id = Some(backend.pid);
                    timing.cached_catalog = backend.uses_cached_catalog();
                    timing.mark("native_worker");
                }
                let cwd = state.directory.path().to_path_buf();
                let mut refresh_credential = None;
                let work = async {
                    let (mut provider, credential, config) = self.read_route_with_config(job.account, &backend, &cwd,
                        if oauth {Some(&job.provider.model)} else {None}).await?;
                    job.check_route(ops, &provider, &job.model)?;
                    let quota_identity = if credential.is_some() {
                        Some(crate::operations::quota::identity(job.account,credential.as_ref()))
                    } else if provider.auth.starts_with(crate::oauth::AUTH) {
                        Some(ops.quota_identity(job.account,&job.provider))
                    } else {None};
                    let mut quota_events = backend.rpc.subscribe_quota();
                    let mut quota_events_open=true;
                    refresh_credential = credential;
                    provider.model.clone_from(&job.model);
                    if http {
                        // Native config is still read on every request. A changed effective
                        // config cannot reuse a thread or the process's startup configuration.
                        let config = warm::inference_config_digest(&config)?;
                        if state.config.is_some_and(|old| old != config) {
                            return Err(Error::new("NATIVE_CONFIG_CHANGED", "原生配置已变化，重新准备实例。"));
                        }
                        state.config = Some(config);
                    }
                    if let Some(timing) = &mut timing { timing.mark("account_and_route"); }
                    let work = async { match input.take().unwrap() {
                        NativeInput::Response {request, history, outgoing} => crate::responses::run_profiled(
                            &backend.rpc, &provider, &cwd, request, history, outgoing, cancel.clone(), timing.as_mut(),
                            Some(crate::responses::reuse::Reuse {access:&job.access, session:&mut state.session, defaults:backend.response_defaults(&job.model).with_config(&config), continuation:None})).await,
                        NativeInput::Session {start, incoming, outgoing} => crate::native_session::run_with_turn_check(
                            &backend.rpc, &provider, &cwd, start, incoming, outgoing, cancel.clone(),
                            |target| {
                                if target!=job.model {
                                    if !backend.supports_response_model(target){return Err(Error::new("MODEL_NOT_ALLOWED","新模型不在当前隔离进程的模型目录中。"));}
                                    ops.check_switch_target(job.account,target)?;
                                }
                                ops.check_steering_media(&job.access,job.account,target,&features)?;
                                ops.check_inference_route(job.account, &job.access, &job.provider,target)
                            },
                        ).await,
                    }};
                    tokio::pin!(work);
                    let revoked = ops.active_route_lost(job, None);
                    tokio::pin!(revoked);
                    loop { tokio::select! {
                        result = &mut work => break result,
                        event = quota_events.recv(), if quota_events_open => {
                            match event {
                                Ok(event) if event.claim() => {
                                    if let Some(identity)=&quota_identity { let _=ops.publish_quota_reading(job.account,&job.provider,identity.clone(),crate::operations::quota::normalize_reading(&event.message["params"], false)); }
                                },
                                Err(tokio::sync::broadcast::error::RecvError::Closed)=>quota_events_open=false,
                                _=>{},
                            }
                        },
                        _ = &mut revoked, if !http && !cancel.is_cancelled() => cancel.cancel(),
                    }}
                };
                let work = tokio::select! {
                    biased;
                    _ = cancel.cancelled(), if !compact_request => Err(Error::new("REQUEST_CANCELLED", "请求已取消。")),
                    result = work => result,
                };
                let retry_setup = attempt == 0 && work.as_ref().is_err_and(|e| e.code == "NATIVE_CONFIG_CHANGED");
                let keep = http && !compact_request && state.session.is_some() && !cancel.is_cancelled() && work.as_ref().is_ok_and(|s| s.outcome == "completed");
                let start_reaper = keep && state.idle();
                // Backend owns the directory until its process tree has exited, including
                // failure/cancellation on Windows where native files may still be open.
                *backend.response_worker.lock().unwrap() = Some(state);
                if keep {
                    if start_reaper { warm::reap_when_idle(&slot, &backend); }
                } else {
                    cleanup_error = warm::stop_owned(&mut worker).await.err();
                }
                if retry_setup && cleanup_error.is_none() { continue; }
                // Discovery starts only after the turn, never while the caller is
                // waiting for its first model request. It has its own short-lived
                // process and temporary home, with no access to refresh tokens.
                if backend.uses_cached_catalog() && !cancel.is_cancelled()
                    && work.as_ref().is_ok_and(|s| s.outcome == "completed")
                    && let Some(credential) = refresh_credential
                {
                    self.catalog_refresh.schedule(job.account, &home, &workspace, credential, proxy.clone()).await;
                }
                return work;
            }
            unreachable!("setup retries are bounded")
        }.await;
        ops.record_native_health(job.account, &model);
        crate::execution::ExecutionOutcome {
            model,
            cleanup_error,
        }
    }
}

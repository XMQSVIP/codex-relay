//! Download and validate off the request path. Stop old account hosts before publication.
mod watch;
use super::AdminState;
use crate::{
    error::{Error, Result},
    installation::{
        Installation,
        managed::{Action, Candidate, Run},
    },
    operations::NativeChange,
};
use axum::{Json, extract::State, http::StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
pub(super) use watch::watch;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Input {
    action: Action,
    version: Option<String>,
    #[serde(skip)]
    scheduled: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct SettingsInput {
    auto_upgrade: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CancelInput {
    id: Uuid,
}

struct Busy(Arc<AdminState>);
impl Busy {
    fn acquire(state: &Arc<AdminState>) -> Result<Self> {
        if state.shutdown.is_cancelled() {
            return Err(Error::new("SERVICE_DRAINING", "服务正在停止。"));
        }
        if state.busy.swap(true, Ordering::SeqCst) {
            return Err(Error::new("BUSY", "已有原生环境操作在运行，请等待完成。"));
        }
        Ok(Self(state.clone()))
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.busy.store(false, Ordering::SeqCst);
    }
}

pub(super) async fn settings(
    State(state): State<Arc<AdminState>>,
    Json(input): Json<SettingsInput>,
) -> Result<Json<Value>> {
    let _busy = Busy::acquire(&state)?;
    state
        .native_runtime
        .set_auto_upgrade(input.auto_upgrade)
        .await?;
    Ok(Json(json!({"autoUpgrade": input.auto_upgrade})))
}

pub(super) async fn start(
    State(state): State<Arc<AdminState>>,
    Json(input): Json<Input>,
) -> Result<(StatusCode, Json<Value>)> {
    let id = submit(&state, input).await?;
    Ok((StatusCode::ACCEPTED, Json(json!({"id":id}))))
}

pub(super) async fn cancel(
    State(state): State<Arc<AdminState>>,
    Json(input): Json<CancelInput>,
) -> Result<Json<Value>> {
    state.native_runtime.cancel(input.id)?;
    Ok(Json(json!({"id":input.id})))
}

async fn submit(state: &Arc<AdminState>, input: Input) -> Result<Uuid> {
    state
        .native_runtime
        .validate_action(input.action, input.version.as_deref())?;
    let busy = Busy::acquire(state)?;
    let run = state
        .native_runtime
        .begin(input.action, &state.shutdown)
        .await?;
    let id = run.id();
    let owner = state.clone();
    state.tasks.spawn(async move {
        let _busy = busy;
        let result = execute(&owner, &run, input).await;
        run.finish(result);
    });
    Ok(id)
}

async fn execute(state: &Arc<AdminState>, run: &Run, input: Input) -> Result<String> {
    let manager = &state.native_runtime;
    let installation = match input.action {
        Action::Check => {
            let candidate = manager.check(run).await?;
            if !input.scheduled || !run.start_auto_upgrade(&candidate.version)? {
                return Ok(format!("检查完成，官方稳定版为 {}。", candidate.version));
            }
            manager.install(run, candidate).await?
        }
        Action::Install => {
            let candidate = match input.version.as_ref() {
                Some(v) => Candidate::by_tag(v.clone()),
                None => manager.check(run).await?,
            };
            if run.already_active(&candidate.version).await? {
                let status = if input.version.is_none() {
                    "已是最新版本"
                } else {
                    "已启用"
                };
                return Ok(format!("Codex {} {status}，无需切换。", candidate.version));
            }
            manager.install(run, candidate).await?
        }
        Action::Activate => {
            let version = input.version.as_deref().unwrap();
            if run.already_active(version).await? {
                return Ok(format!("Codex {version} 已启用，无需切换。"));
            }
            manager.validate_installed(run, version).await?
        }
        Action::Repair => {
            let version = input.version.as_deref().unwrap();
            let directory = manager.version_directory(version)?;
            require_unused(state, &directory)?;
            let repair = manager.prepare_repair(run, version).await?;
            let _setup = state.account_setup.lock().await;
            let _detection = state.local_detection.lock().await;
            run.phase("activating", "正在恢复已校验的同版本程序…");
            with_unused_version(state, version, || manager.commit_repair(run, &repair)).await?;
            return Ok(format!("Codex {version} 已修复，当前选择未改变。"));
        }
        Action::Remove => {
            let version = input.version.as_deref().unwrap();
            run.phase("removing", "正在删除旧版本…");
            return Ok(match remove_version(state, &run.cancel, version).await? {
                Removal::Deleted => format!("Codex {version} 已删除。"),
                Removal::Deferred => {
                    format!("Codex {version} 已移出版本列表，后台将重试清理文件。")
                }
            });
        }
    };
    let cleanup = publish_version(state, run, &installation, &input).await?;
    // Account start still follows the existing account enable switch and pool.
    super::activation::start_enabled(state);
    Ok(cleanup.into())
}

async fn publish_version(
    state: &AdminState,
    run: &Run,
    installation: &Installation,
    input: &Input,
) -> Result<&'static str> {
    let manager = &state.native_runtime;
    manager.check_activation(run)?;
    let verified = manager.candidate_stamp(installation)?;
    let unchanged = || {
        if manager.candidate_stamp(installation)? != verified {
            return Err(Error::new(
                "CODEX_CHANGED",
                "待启用的程序已变化，未切换版本。",
            ));
        }
        Ok(())
    };
    let policy = if input.scheduled {
        NativeChange::WhenIdle
    } else {
        NativeChange::Force
    };
    let pause = || async {
        // Account creation can continue during a long automatic wait.
        let direct = state.profiles.direct_accounts().await;
        manager.check_activation(run)?;
        let admission = state.operations.pause_native(policy, direct.clone())?;
        let registrations = state.profiles.pause_native(policy, direct.clone())?;
        Ok((admission, registrations, direct))
    };
    let ((admission, registrations, direct), waited) = match policy {
        NativeChange::Force => {
            run.phase("activating", "校验通过，正在中断原生请求并停止旧版实例…");
            (pause().await?, false)
        }
        NativeChange::WhenIdle => activate_when_idle(run, pause).await?,
    };
    // Cancellation has already been sent to every native request and parked
    // turn. Await teardown, not normal completion. Setup also covers proxy
    // restarts, and local detection can run without an account lease.
    let switch = async {
        admission.wait_for_cleanup().await;
        let _setup = state.account_setup.lock().await;
        let _detection = state.local_detection.lock().await;
        manager.check_activation(run)?;
        if waited {
            // Check path containment and file type again before opening a file
            // that may have been replaced while requests were still active.
            manager.candidate_stamp(installation)?;
            manager.verify_digest(installation).await?;
            manager.check_activation(run)?;
        }
        unchanged()?;
        state
            .profiles
            .stop_native_workers(&direct)
            .await
            .map_err(|error| {
                Error::new(
                    "CODEX_STOP_FAILED",
                    &format!(
                        "旧版实例未能全部停止，未切换版本。请重试（{}）。",
                        error.code
                    ),
                )
            })?;
        admission.publish(|| {
            unchanged()?;
            manager.activate(run, installation)
        })
    };
    tokio::select! {
        biased;
        _ = run.cancel.cancelled() => run.check_cancelled()?,
        result = tokio::time::timeout(Duration::from_secs(60), switch) => {
            result.map_err(|_| Error::new("CODEX_STOP_TIMEOUT", "等待旧版实例退出超时，未切换版本。请稍后重试。"))??;
        }
    }
    drop(registrations);
    drop(admission);
    // Publication has committed. A cleanup failure must not turn a
    // successful switch into a failed upgrade or roll back the config.
    if let Err(error) = manager.record_activation(run, installation) {
        crate::service_log::event!("codex_history_failed: {}", error.code);
        return Ok("版本记录未保存，已跳过旧版本清理。");
    }
    Ok(prune_versions(state).await)
}

fn require_unused(state: &AdminState, directory: &std::path::Path) -> Result<()> {
    let canonical = directory.canonicalize()?;
    if state.profiles.native_path_in_use(directory)
        || (canonical != directory && state.profiles.native_path_in_use(&canonical))
    {
        return Err(Error::new(
            "CODEX_VERSION_IN_USE",
            "仍有账户进程使用此版本，请先停止相关账户实例。",
        ));
    }
    Ok(())
}

enum Removal {
    Deleted,
    Deferred,
}

async fn remove_version(
    state: &AdminState,
    cancel: &CancellationToken,
    version: &str,
) -> Result<Removal> {
    let trash = with_unused_version(state, version, || {
        state.native_runtime.detach(cancel, version)
    })
    .await?;
    // Admission is open again. The detached version is no longer selectable.
    if tokio::fs::remove_dir_all(trash).await.is_err() {
        crate::service_log::event!("codex_cleanup_deferred: {version}");
        return Ok(Removal::Deferred);
    }
    Ok(Removal::Deleted)
}

// Repair and deletion share the same gate. Downloads and probes stay outside it.
async fn with_unused_version<T>(
    state: &AdminState,
    version: &str,
    apply: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let manager = &state.native_runtime;
    let directory = manager.version_directory(version)?;
    let direct = state.profiles.direct_accounts().await;
    state.operations.with_idle_native_change(&direct, || {
        state.profiles.with_no_native_inference(&direct, || {
            require_unused(state, &directory)?;
            apply()
        })
    })
}

async fn prune_versions(state: &AdminState) -> &'static str {
    let mut notice = "";
    for version in state.native_runtime.pending_cleanup() {
        match remove_version(state, &state.shutdown, &version).await {
            Ok(Removal::Deleted) => {}
            Ok(Removal::Deferred) => notice = "部分旧版本文件未能立即删除，后台将重试清理。",
            Err(error) if matches!(error.code.as_str(), "BUSY" | "CODEX_VERSION_IN_USE") => {
                if notice.is_empty() {
                    notice = "旧版本仍在使用，空闲后自动清理。";
                }
            }
            Err(error) => {
                crate::service_log::event!("codex_cleanup_deferred: {version} {}", error.code);
                notice = "部分旧版本暂未清理。";
            }
        }
    }
    notice
}

// Only scheduled upgrades wait. Recheck admission, pending callbacks and
// the saved config on each attempt without holding guards during the delay.
async fn activate_when_idle<T, F: std::future::Future<Output = Result<T>>>(
    run: &Run,
    mut pause: impl FnMut() -> F,
) -> Result<(T, bool)> {
    let mut waited = false;
    loop {
        run.phase("activating", "校验通过，正在停止旧版实例并启用新版…");
        run.check_cancelled()?;
        match pause().await {
            Err(error) if error.code == "BUSY" => {
                waited = true;
                run.phase("waiting", "自动升级正在等待原生账户的请求、登录、维护和工具回调结束。可取消等待后手动强制切换。");
                tokio::select! {
                    _ = run.cancel.cancelled() => run.check_cancelled()?,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
            result => return result.map(|guards| (guards, waited)),
        }
    }
}

async fn prune_staging(state: &Arc<AdminState>) {
    let state = state.clone();
    // Keep both guards inside the blocking task, even if maintenance is dropped.
    let result = tokio::task::spawn_blocking(move || {
        let manager = &state.native_runtime;
        if !manager.has_staging() {
            return Ok(());
        }
        let _busy = Busy::acquire(&state)?;
        manager.cleanup_staging(&state.shutdown, |dir| require_unused(&state, dir).is_err())
    })
    .await;
    match result {
        Ok(Err(error)) if error.code != "BUSY" => {
            crate::service_log::event!("codex_staging_cleanup_deferred: {}", error.code)
        }
        Err(_) => crate::service_log::event!("codex_staging_cleanup_failed"),
        _ => {}
    }
}

pub(super) fn maintain(state: &Arc<AdminState>) {
    let weak = Arc::downgrade(state);
    let shutdown = state.shutdown.clone();
    state.tasks.spawn(async move {
        let mut ticks = tokio::time::interval(Duration::from_secs(60));
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! { _ = shutdown.cancelled() => break, _ = ticks.tick() => {} }
            let Some(state) = weak.upgrade() else { break };
            // The first interval tick runs at startup, even without retired versions.
            prune_staging(&state).await;
            // A busy service can defer pruning. Retry without replacing
            // the user's last operation or waiting for idle workers.
            if !state.native_runtime.pending_cleanup().is_empty()
                && !state.busy.swap(true, Ordering::SeqCst)
            {
                let _busy = Busy(state.clone());
                if let Ok(_lock) = state.native_runtime.lock_versions() {
                    prune_versions(&state).await;
                }
            }
            if state.native_runtime.due(crate::now_ms()) {
                // Only this scheduled check may continue into an opted-in upgrade.
                if let Err(error) = submit(
                    &state,
                    Input {
                        action: Action::Check,
                        version: None,
                        scheduled: true,
                    },
                )
                .await
                {
                    if !matches!(error.code.as_str(), "BUSY" | "SERVICE_DRAINING") {
                        crate::service_log::event!("codex_update_check_failed: {}", error.code);
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::installation::managed::{Manager, mock_latest, test_release};

    fn manual(action: Action, installation: &Installation) -> Input {
        let version = installation
            .app_server_version
            .as_deref()
            .unwrap()
            .strip_prefix("codex-cli ")
            .unwrap();
        serde_json::from_value(json!({"action": action, "version": version})).unwrap()
    }

    async fn isolated_state(dir: &std::path::Path) -> Arc<AdminState> {
        let mut state = AdminState::new(4317, dir.join("accounts"), "a".repeat(64))
            .await
            .unwrap();
        Arc::get_mut(&mut state).unwrap().native_runtime = Arc::new(Manager::open(
            dir.join("native-codex"),
            dir.join("launch.json"),
        ));
        state
    }

    async fn publish(state: &AdminState, installation: &Installation) {
        let run = state
            .native_runtime
            .begin(Action::Activate, &state.shutdown)
            .await
            .unwrap();
        assert_eq!(
            publish_version(
                state,
                &run,
                installation,
                &manual(Action::Activate, installation)
            )
            .await
            .unwrap(),
            ""
        );
        run.finish(Ok("activated".into()));
    }

    #[tokio::test]
    #[cfg(any(unix, windows))]
    async fn selecting_the_current_release_keeps_inflight_work_and_hosts_alive() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = isolated_state(dir.path()).await;
        let manager = Arc::get_mut(&mut Arc::get_mut(&mut state).unwrap().native_runtime).unwrap();
        let registry = mock_latest(manager, "0.180.0").await;
        let manager = &state.native_runtime;
        let current = test_release(manager, "0.180.0");
        publish(&state, &current).await;
        let config = dir.path().join("launch.json");
        let history = dir.path().join("native-codex/history.json");
        let original = (
            std::fs::read(&config).unwrap(),
            std::fs::read(&history).unwrap(),
        );
        let id = state.profiles.create("active").await.unwrap().id;
        state
            .operations
            .register_accounts(&state.profiles.metadata().await)
            .unwrap();
        let host = state.profiles.test_native_host(id, &current).await;
        let cancel = CancellationToken::new();
        let active = state
            .profiles
            .register_inference(id, cancel.clone())
            .unwrap();
        let lease = state
            .operations
            .begin(Some(id), None, "inference", "test", true)
            .unwrap();
        assert!(manager.snapshot(None, |_| false).latest_version.is_none());
        for input in [
            serde_json::from_value(json!({"action":"install"})).unwrap(),
            manual(Action::Install, &current),
            manual(Action::Activate, &current),
        ] {
            let run = manager.begin(input.action, &state.shutdown).await.unwrap();
            let result = tokio::time::timeout(Duration::from_secs(5), execute(&state, &run, input))
                .await
                .expect("same-version selection must not wait for active requests");
            assert!(result.as_ref().unwrap().contains("无需切换"));
            run.finish(result);
        }
        std::fs::write(&current.app_server_executable, "bad! binary").unwrap();
        let run = manager
            .begin(Action::Install, &state.shutdown)
            .await
            .unwrap();
        let result = execute(&state, &run, manual(Action::Install, &current)).await;
        assert_eq!(result.as_ref().unwrap_err().code, "CODEX_INTEGRITY");
        run.finish(result);
        assert!(manager.snapshot(Some(&current), |_| false).versions[0].needs_repair);
        assert!(!cancel.is_cancelled());
        assert!(host.alive().await);
        assert_eq!(
            (
                std::fs::read(config).unwrap(),
                std::fs::read(history).unwrap()
            ),
            original
        );
        drop((active, lease));
        state.profiles.shutdown().await;
        registry.abort();
    }

    #[tokio::test]
    async fn only_scheduled_opted_in_checks_install_and_validation_failure_keeps_the_selection() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = isolated_state(dir.path()).await;
        let manager = Arc::get_mut(&mut Arc::get_mut(&mut state).unwrap().native_runtime).unwrap();
        let registry = mock_latest(manager, "0.10.0").await;
        let manager = &state.native_runtime;
        let first = test_release(manager, "0.9.0");
        publish(&state, &first).await;
        let next = test_release(manager, "0.10.0");
        std::fs::write(next.app_server_executable, "corrupt").unwrap();
        let original = std::fs::read(dir.path().join("launch.json")).unwrap();
        for (enabled, scheduled) in [(false, true), (true, false), (true, true)] {
            manager.set_auto_upgrade(enabled).await.unwrap();
            let mut input: Input = serde_json::from_value(json!({"action":"check"})).unwrap();
            assert!(!input.scheduled);
            input.scheduled = scheduled;
            let run = manager.begin(Action::Check, &state.shutdown).await.unwrap();
            let result = execute(&state, &run, input).await;
            let view = manager.snapshot(None, |_| false);
            assert_eq!(view.latest_version.as_deref(), Some("0.10.0"));
            assert_eq!(view.auto_upgrade, enabled);
            if enabled && scheduled {
                assert_eq!(view.operation.unwrap().action, Action::Install);
                assert_eq!(result.as_ref().unwrap_err().code, "CODEX_INTEGRITY");
            } else {
                assert_eq!(view.operation.unwrap().action, Action::Check);
                assert!(result.is_ok());
            }
            run.finish(result);
            assert_eq!(
                std::fs::read(dir.path().join("launch.json")).unwrap(),
                original
            );
        }
        registry.abort();
    }

    #[tokio::test]
    async fn auto_upgrade_skips_the_rolled_back_version_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let state = isolated_state(dir.path()).await;
        let manager = &state.native_runtime;
        let first = test_release(manager, "0.9.0");
        publish(&state, &first).await;
        let second = test_release(manager, "0.10.0");
        publish(&state, &second).await;
        manager.set_auto_upgrade(true).await.unwrap();
        publish(&state, &first).await;
        drop(state);
        let state = isolated_state(dir.path()).await;
        let manager = &state.native_runtime;
        let run = manager.begin(Action::Check, &state.shutdown).await.unwrap();
        assert!(!run.start_auto_upgrade("0.10.0").unwrap());
        assert!(run.start_auto_upgrade("0.10.1").unwrap());
        let third = test_release(manager, "0.10.1");
        let id = state.profiles.create("standby").await.unwrap().id;
        #[cfg(any(unix, windows))]
        let host = state.profiles.test_native_host(id, &first).await;
        let cancel = CancellationToken::new();
        let active = state
            .profiles
            .register_inference(id, cancel.clone())
            .unwrap();
        let scheduled = Input {
            action: Action::Check,
            version: None,
            scheduled: true,
        };
        let direct_cancel = CancellationToken::new();
        let (result, _direct_work) = tokio::join!(biased;
            tokio::time::timeout(Duration::from_secs(5), publish_version(&state, &run, &third, &scheduled)),
            async {
                assert_eq!(manager.snapshot(None, |_| false).operation.unwrap().phase, "waiting");
                let saved: Installation = serde_json::from_slice(&std::fs::read(dir.path().join("launch.json")).unwrap()).unwrap();
                assert_eq!(saved, first);
                assert!(!cancel.is_cancelled());
                #[cfg(any(unix, windows))]
                assert!(host.alive().await);
                // A new API Key account may come online while native work is draining.
                let api = state.profiles.create_configured("direct", "api-key", None, "", false).await.unwrap().id;
                state.operations.register_accounts(&state.profiles.metadata().await).unwrap();
                let lease = state.operations.begin(Some(api), None, "inference", "test", true).unwrap();
                let registration = state.profiles.register_inference(api, direct_cancel.clone()).unwrap();
                drop(active);
                (lease, registration)
            }
        );
        assert_eq!(
            result
                .expect("direct traffic must not block auto upgrade")
                .unwrap(),
            ""
        );
        assert!(!direct_cancel.is_cancelled());
        assert!(!cancel.is_cancelled());
        #[cfg(any(unix, windows))]
        assert!(!host.alive().await);
        run.finish(Ok("upgraded".into()));
        assert!(first.app_server_executable.is_file());
        assert!(!second.app_server_executable.exists());
        assert!(third.app_server_executable.is_file());
    }

    #[tokio::test]
    #[cfg(any(unix, windows))]
    async fn repair_gate_protects_live_workers_and_registered_requests() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = isolated_state(dir.path()).await;
        let manager = Arc::get_mut(&mut Arc::get_mut(&mut state).unwrap().native_runtime).unwrap();
        let registry = mock_latest(manager, "0.179.0").await;
        let manager = &state.native_runtime;
        let old = test_release(manager, "0.179.0");
        let id = state.profiles.create("standby").await.unwrap().id;
        let host = state.profiles.test_native_host(id, &old).await;
        std::fs::remove_file(&old.app_server_executable).unwrap();
        let run = manager
            .begin(Action::Repair, &state.shutdown)
            .await
            .unwrap();
        let error = execute(&state, &run, manual(Action::Repair, &old))
            .await
            .unwrap_err();
        registry.abort();
        assert_eq!(error.code, "CODEX_VERSION_IN_USE");
        assert!(host.alive().await);
        state.profiles.stop(id).await.unwrap();
        drop(host);
        let active = state
            .profiles
            .register_inference(id, CancellationToken::new())
            .unwrap();
        let result = with_unused_version(&state, "0.179.0", || Ok(())).await;
        assert_eq!(result.unwrap_err().code, "BUSY");
        drop(active);
        with_unused_version(&state, "0.179.0", || Ok(()))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn waiting_upgrade_rechecks_files_before_stopping_any_host() {
        for remove in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let state = isolated_state(dir.path()).await;
            let manager = &state.native_runtime;
            let old = test_release(manager, "0.179.0");
            publish(&state, &old).await;
            let new = test_release(manager, "0.180.0");
            let id = state.profiles.create("standby").await.unwrap().id;
            #[cfg(any(unix, windows))]
            let host = state.profiles.test_native_host(id, &old).await;
            let active = state
                .profiles
                .register_inference(id, CancellationToken::new())
                .unwrap();
            let run = manager.begin(Action::Check, &state.shutdown).await.unwrap();
            let input = Input {
                action: Action::Check,
                scheduled: true,
                version: None,
            };
            let (result, ()) = tokio::join!(biased;
                publish_version(&state, &run, &new, &input),
                async {
                    assert_eq!(manager.snapshot(None, |_| false).operation.unwrap().phase, "waiting");
                    let file = &new.app_server_executable;
                    if remove {
                        std::fs::remove_file(file).unwrap();
                    } else {
                        let modified = file.metadata().unwrap().modified().unwrap();
                        std::fs::write(file, b"bad! binary").unwrap();
                        std::fs::File::options().write(true).open(file).unwrap().set_modified(modified).unwrap();
                    }
                    drop(active);
                }
            );
            assert_eq!(
                result.unwrap_err().code,
                if remove {
                    "INSTALLATION_MISSING"
                } else {
                    "CODEX_INTEGRITY"
                }
            );
            let saved: Installation =
                serde_json::from_slice(&std::fs::read(dir.path().join("launch.json")).unwrap())
                    .unwrap();
            assert_eq!(saved, old);
            #[cfg(any(unix, windows))]
            assert!(host.alive().await);
            assert!(
                state
                    .profiles
                    .register_inference(id, CancellationToken::new())
                    .is_ok()
            );
            assert!(manager.pending_cleanup().is_empty());
            state.profiles.shutdown().await;
        }
    }

    #[tokio::test]
    async fn upgrades_retain_the_actual_previous_selection_even_after_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let state = isolated_state(dir.path()).await;
        let manager = &state.native_runtime;
        let first = test_release(manager, "0.165.0");
        publish(&state, &first).await;
        let second = test_release(manager, "0.166.0");
        publish(&state, &second).await;
        let cancel = CancellationToken::new();
        let active = state
            .profiles
            .register_inference(Uuid::new_v4(), cancel.clone())
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), publish(&state, &first))
            .await
            .expect("rollback must signal cancellation immediately");
        assert!(cancel.is_cancelled());
        drop(active);
        assert!(second.app_server_executable.is_file());
        let third = test_release(manager, "0.167.0");
        publish(&state, &third).await;
        assert!(first.app_server_executable.is_file());
        assert!(
            !second
                .app_server_executable
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .exists()
        );
        publish(&state, &first).await;
        assert!(third.app_server_executable.is_file());
        assert_eq!(manager.snapshot(None, |_| false).versions.len(), 2);
        drop(state);

        // Returning from another installation mode keeps the last managed
        // selection even when a higher version remains on disk.
        std::fs::remove_file(dir.path().join("launch.json")).unwrap();
        let state = isolated_state(dir.path()).await;
        let fourth = test_release(&state.native_runtime, "0.168.0");
        publish(&state, &fourth).await;
        assert!(first.app_server_executable.is_file());
        assert!(fourth.app_server_executable.is_file());
        assert!(!third.app_server_executable.exists());
    }

    #[tokio::test]
    async fn failed_or_cancelled_publication_does_not_prune_any_versions() {
        let dir = tempfile::tempdir().unwrap();
        let state = isolated_state(dir.path()).await;
        let manager = &state.native_runtime;
        let first = test_release(manager, "0.165.0");
        publish(&state, &first).await;
        let second = test_release(manager, "0.166.0");
        publish(&state, &second).await;
        let third = test_release(manager, "0.167.0");
        let cancel = CancellationToken::new();
        let _active = state
            .profiles
            .register_inference(Uuid::new_v4(), cancel.clone())
            .unwrap();
        for expected in ["CODEX_CANCELLED", "CONFIG_CONFLICT"] {
            let run = manager
                .begin(Action::Install, &state.shutdown)
                .await
                .unwrap();
            if expected == "CODEX_CANCELLED" {
                manager.cancel(run.id()).unwrap();
            } else {
                std::fs::write(dir.path().join("launch.json"), b"external change").unwrap();
            }
            assert_eq!(
                publish_version(&state, &run, &third, &manual(Action::Install, &third))
                    .await
                    .unwrap_err()
                    .code,
                expected
            );
            assert!(!cancel.is_cancelled());
            assert!(manager.pending_cleanup().is_empty());
            assert!(first.app_server_executable.is_file());
            assert!(second.app_server_executable.is_file());
            assert!(third.app_server_executable.is_file());
        }
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn manual_upgrade_interrupts_native_work_and_commits_only_after_the_host_exits() {
        use futures_util::FutureExt;
        let dir = tempfile::tempdir().unwrap();
        let state = isolated_state(dir.path()).await;
        let manager = &state.native_runtime;
        let first = test_release(manager, "0.165.0");
        publish(&state, &first).await;
        let second = test_release(manager, "0.166.0");
        publish(&state, &second).await;
        let third = test_release(manager, "0.167.0");
        let run = manager
            .begin(Action::Install, &state.shutdown)
            .await
            .unwrap();
        let id = state.profiles.create("active").await.unwrap().id;
        let api = state
            .profiles
            .create_configured("direct", "api-key", None, "", false)
            .await
            .unwrap()
            .id;
        state
            .operations
            .register_accounts(&state.profiles.metadata().await)
            .unwrap();
        let host = state.profiles.test_native_host(id, &second).await;
        let activity = host.response_activity.read().await;
        let lease = state
            .operations
            .begin(Some(id), None, "inference", "test", true)
            .unwrap();
        let direct_lease = state
            .operations
            .begin(Some(api), None, "inference", "test", true)
            .unwrap();
        let cancel = CancellationToken::new();
        let active = state
            .profiles
            .register_inference(id, cancel.clone())
            .unwrap();
        let untouched = CancellationToken::new();
        let direct = state
            .profiles
            .register_inference(api, untouched.clone())
            .unwrap();
        let saved = || {
            serde_json::from_slice::<Installation>(
                &std::fs::read(dir.path().join("launch.json")).unwrap(),
            )
            .unwrap()
        };
        {
            let input = manual(Action::Install, &third);
            let change = publish_version(&state, &run, &third, &input);
            tokio::pin!(change);
            assert!(change.as_mut().now_or_never().is_none());
            assert!(cancel.is_cancelled() && !untouched.is_cancelled());
            assert_eq!(manager.cancel(run.id()).unwrap_err().code, "BUSY");
            assert_eq!(saved(), second);
            assert!(
                state
                    .profiles
                    .register_inference(id, CancellationToken::new())
                    .is_err()
            );
            drop((lease, active));
            assert!(change.as_mut().now_or_never().is_none());
            assert!(host.alive().await);
            assert_eq!(saved(), second);
            drop(activity);
            let notice = tokio::time::timeout(Duration::from_secs(5), change)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(notice, "");
        }
        assert!(!host.alive().await);
        assert_eq!(saved(), third);
        assert!(!untouched.is_cancelled());
        assert!(!first.app_server_executable.exists());
        assert!(second.app_server_executable.is_file());
        run.finish(Ok("activated".into()));
        drop((direct_lease, direct));
    }

    #[tokio::test]
    #[cfg(any(unix, windows))]
    async fn staging_cleanup_retries_after_busy_install_lock_and_live_worker() {
        use crate::installation::managed::staged_extraction;
        let dir = tempfile::tempdir().unwrap();
        let state = isolated_state(dir.path()).await;
        let manager = &state.native_runtime;
        let mut current = test_release(manager, "0.180.0");
        publish(&state, &current).await;
        let orphan = staged_extraction(manager);
        let busy = Busy::acquire(&state).unwrap();
        prune_staging(&state).await;
        assert!(orphan.exists());
        drop(busy);
        let lock = manager.lock_versions().unwrap();
        prune_staging(&state).await;
        assert!(orphan.exists());
        drop(lock);
        let live = staged_extraction(manager);
        current.app_server_executable = live.clone();
        let id = state.profiles.create("active").await.unwrap().id;
        let host = state.profiles.test_native_host(id, &current).await;
        prune_staging(&state).await;
        assert!(orphan.exists());
        assert!(live.exists());
        assert!(host.alive().await);
        state.profiles.shutdown().await;
        drop(host);
        prune_staging(&state).await;
        assert!(!orphan.exists());
        assert!(!live.exists());
    }

    #[tokio::test]
    async fn new_native_work_defers_old_version_pruning_until_idle_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let state = isolated_state(dir.path()).await;
        let manager = &state.native_runtime;
        let first = test_release(manager, "0.165.0");
        publish(&state, &first).await;
        let second = test_release(manager, "0.166.0");
        publish(&state, &second).await;
        let third = test_release(manager, "0.167.0");
        let run = manager
            .begin(Action::Install, &state.shutdown)
            .await
            .unwrap();
        manager.activate(&run, &third).unwrap();
        manager.record_activation(&run, &third).unwrap();
        let native = state
            .profiles
            .register_inference(Uuid::new_v4(), CancellationToken::new())
            .unwrap();
        assert!(prune_versions(&state).await.contains("空闲"));
        assert!(first.app_server_executable.is_file());
        run.finish(Ok("activated".into()));
        drop(native);
        let later = test_release(manager, "0.168.0");
        drop(state);
        let state = isolated_state(dir.path()).await;
        let _lock = state.native_runtime.lock_versions().unwrap();
        assert_eq!(prune_versions(&state).await, "");
        assert!(!first.app_server_executable.exists());
        assert!(second.app_server_executable.is_file());
        assert!(third.app_server_executable.is_file());
        assert!(later.app_server_executable.is_file());
        assert!(state.native_runtime.pending_cleanup().is_empty());
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn stop_failure_preserves_selection_and_retry_stops_the_remaining_host() {
        let dir = tempfile::tempdir().unwrap();
        let state = isolated_state(dir.path()).await;
        let manager = &state.native_runtime;
        let first = test_release(manager, "0.9.0");
        publish(&state, &first).await;
        let second = test_release(manager, "0.10.0");
        let id = state.profiles.create("worker").await.unwrap().id;
        let host = state.profiles.test_native_host(id, &first).await;
        host.stop_failure.store(true, Ordering::SeqCst);
        let run = manager
            .begin(Action::Activate, &state.shutdown)
            .await
            .unwrap();
        let error = publish_version(&state, &run, &second, &manual(Action::Activate, &second))
            .await
            .unwrap_err();
        assert_eq!(error.code, "CODEX_STOP_FAILED");
        run.finish(Err(error));
        assert!(host.alive().await);
        assert!(
            state
                .profiles
                .register_inference(id, CancellationToken::new())
                .is_ok()
        );
        let saved: Installation =
            serde_json::from_slice(&std::fs::read(dir.path().join("launch.json")).unwrap())
                .unwrap();
        assert_eq!(saved, first);
        host.stop_failure.store(false, Ordering::SeqCst);
        publish(&state, &second).await;
        assert!(!host.alive().await);
    }

    #[tokio::test]
    async fn timeout_or_dropped_switch_leaves_the_old_selection_and_reopens_admission() {
        use futures_util::FutureExt;
        let dir = tempfile::tempdir().unwrap();
        let state = isolated_state(dir.path()).await;
        let manager = &state.native_runtime;
        let first = test_release(manager, "0.9.0");
        publish(&state, &first).await;
        let second = test_release(manager, "0.10.0");
        let id = Uuid::new_v4();
        state
            .operations
            .register_accounts(&[(id, "account".into())])
            .unwrap();
        let setup = state.account_setup.lock().await;
        for timeout in [true, false] {
            let run = manager
                .begin(Action::Activate, &state.shutdown)
                .await
                .unwrap();
            let input = manual(Action::Activate, &second);
            let mut change = Box::pin(publish_version(&state, &run, &second, &input));
            assert!(change.as_mut().now_or_never().is_none());
            assert!(
                state
                    .profiles
                    .register_inference(id, CancellationToken::new())
                    .is_err()
            );
            if timeout {
                // Only advance the blocked switch. Each begin() uses real PowerShell on Windows.
                tokio::time::pause();
                let error = change.await.unwrap_err();
                tokio::time::resume();
                assert_eq!(error.code, "CODEX_STOP_TIMEOUT");
            } else {
                drop(change);
            }
            let saved: Installation =
                serde_json::from_slice(&std::fs::read(dir.path().join("launch.json")).unwrap())
                    .unwrap();
            assert_eq!(saved, first);
            assert!(
                state
                    .operations
                    .begin_account_maintenance(id, "management", "auto_start")
                    .is_ok()
            );
            assert!(
                state
                    .profiles
                    .register_inference(id, CancellationToken::new())
                    .is_ok()
            );
        }
        drop(setup);
    }

    #[tokio::test]
    async fn activation_rechecks_after_busy_and_cancellation_prevents_publication() {
        let dir = tempfile::tempdir().unwrap();
        let manager = Arc::new(Manager::open(
            dir.path().join("managed"),
            dir.path().join("config"),
        ));
        let shutdown = CancellationToken::new();
        let run = manager.begin(Action::Activate, &shutdown).await.unwrap();
        let mut attempts = 0;
        activate_when_idle(&run, || {
            attempts += 1;
            std::future::ready(if attempts == 1 {
                Err(Error::new("BUSY", "pending"))
            } else {
                Ok(())
            })
        })
        .await
        .unwrap();
        assert_eq!(attempts, 2);
        run.finish(Ok("activated".into()));
        for stop in [false, true] {
            let run = manager.begin(Action::Install, &shutdown).await.unwrap();
            let mut attempts = 0;
            let (result, ()) = tokio::join!(biased;
                activate_when_idle(&run, || {
                    attempts += 1;
                    std::future::ready(Err::<(), _>(Error::new("BUSY", "pending")))
                }),
                async {
                    assert_eq!(manager.snapshot(None, |_| false).operation.unwrap().phase,"waiting");
                    if stop { shutdown.cancel(); } else { manager.cancel(run.id()).unwrap(); }
                }
            );
            assert_eq!(result.unwrap_err().code, "CODEX_CANCELLED");
            assert_eq!(attempts, 1);
        }
    }
}

//! Per-account worker slots, status, cancellation and service shutdown.

use super::{InferenceRegistration, ProfileView, Profiles, Slot};
use crate::{
    backend::Backend,
    error::{Error, Result},
    installation,
    operations::NativeChange,
};
use serde_json::{Value, json};
use std::{collections::HashSet, sync::Arc};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

struct NativePause<'a>(&'a Profiles);

impl Drop for NativePause<'_> {
    fn drop(&mut self) {
        self.0.inference.lock().unwrap().direct_during_switch = None;
    }
}

impl super::InferenceRegistry {
    fn has_native_work(&self, direct: &HashSet<Uuid>) -> bool {
        self.active
            .keys()
            .chain(self.retained.keys())
            .any(|id| !direct.contains(id))
    }
}

impl Profiles {
    pub(crate) fn native_path_in_use(&self, directory: &std::path::Path) -> bool {
        self.runtime_clients
            .lock()
            .unwrap()
            .values()
            .flatten()
            .filter_map(std::sync::Weak::upgrade)
            .any(|backend| backend.executable.starts_with(directory))
    }

    pub(crate) async fn direct_accounts(&self) -> Arc<HashSet<Uuid>> {
        let accounts: Vec<_> = self
            .records
            .lock()
            .await
            .iter()
            .map(|p| (p.id, p.source == "api-key"))
            .collect();
        let mut direct = HashSet::from([crate::operations::DESKTOP_ACCOUNT]);
        for (id, api_key) in accounts {
            // A native turn admitted before switching to B may still own its process.
            if api_key || (self.official_settings(id).is_some() && !self.has_worker(id).await) {
                direct.insert(id);
            }
        }
        Arc::new(direct)
    }

    /// Close registration before cancelling. An already admitted request must
    /// not register late or park another callback during the switch.
    pub(crate) fn pause_native(
        &self,
        policy: NativeChange,
        direct: Arc<HashSet<Uuid>>,
    ) -> Result<impl Drop + '_> {
        let mut registry = self.inference.lock().unwrap();
        if registry.direct_during_switch.is_some()
            || (policy == NativeChange::WhenIdle
                && (registry.has_native_work(&direct) || self.has_active_login()))
        {
            return Err(Error::new("BUSY", "账户仍有请求、登录或工具回调在进行。"));
        }
        registry.direct_during_switch = Some(direct.clone());
        if policy == NativeChange::Force {
            for (id, requests) in registry.active.iter().chain(&registry.retained) {
                if !direct.contains(id) {
                    for cancel in requests.values() {
                        cancel.cancel();
                    }
                }
            }
        }
        Ok(NativePause(self))
    }

    // Admission and account setup are paused by the caller. The existing stop
    // path awaits the last activity lease and confirms process-tree exit.
    pub(crate) async fn stop_native_workers(&self, direct: &HashSet<Uuid>) -> Result<()> {
        use futures_util::StreamExt;
        self.catalog_refresh.shutdown().await;
        let ids: Vec<_> = self
            .slots
            .lock()
            .await
            .keys()
            .copied()
            .filter(|id| !direct.contains(id))
            .collect();
        let mut stops = futures_util::stream::iter(ids)
            .map(|id| self.stop(id))
            .buffer_unordered(4);
        let mut failure = None;
        while let Some(result) = stops.next().await {
            if let Err(error) = result {
                failure.get_or_insert(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }

    pub(crate) fn with_no_native_inference<T>(
        &self,
        direct: &HashSet<Uuid>,
        apply: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let registry = self.inference.lock().unwrap();
        if registry.direct_during_switch.is_some() || registry.has_native_work(direct) {
            return Err(Error::new(
                "BUSY",
                "仍有请求或工具回调在进行，请完成后再修复或删除版本。",
            ));
        }
        apply()
    }

    // A weak registry keeps identity readable while inference owns the worker slot.
    pub(super) fn track_client(&self, id: uuid::Uuid, backend: &Arc<Backend>) {
        let mut registry = self.runtime_clients.lock().unwrap();
        registry.retain(|_, clients| {
            clients.retain(|b| b.strong_count() > 0);
            !clients.is_empty()
        });
        let clients = registry.entry(id).or_default();
        if !clients.iter().any(|b| b.ptr_eq(&Arc::downgrade(backend))) {
            clients.push(Arc::downgrade(backend));
        }
    }
    async fn current_clients(&self, id: uuid::Uuid) -> Vec<super::RuntimeClient> {
        let backends: Vec<_> = self
            .runtime_clients
            .lock()
            .unwrap()
            .get(&id)
            .into_iter()
            .flatten()
            .filter_map(std::sync::Weak::upgrade)
            .collect();
        let mut clients = Vec::new();
        for backend in backends {
            if backend.alive().await {
                clients.push(super::RuntimeClient {
                    pid: backend.pid,
                    app_server_version: backend.installation.app_server_version.clone(),
                    app_server_sha256: backend.installation.app_server_sha256.clone(),
                    client_info: backend.client_info.clone(),
                    user_agent: backend.user_agent.clone(),
                });
            }
        }
        clients.sort_by_key(|client| client.pid);
        clients
    }
    pub(crate) async fn drain_outdated(&self, current: &installation::Installation) {
        self.continuations.set_runtime(current);
        self.drain_idle(current, true).await;
    }

    /// A hard failure or expired grace period also retires matching standby hosts. Never
    /// publish the rejected installation as the verified continuation runtime.
    pub(crate) async fn drain_rejected(&self, rejected: &installation::Installation) {
        self.drain_idle(rejected, installation::reuse_only(rejected))
            .await;
    }

    /// Selection owns the slot until its activity lease is registered. Never
    /// enqueue a writer behind an active turn: a parked callback still needs a
    /// read lease to finish on the same process.
    async fn drain_idle(&self, observed: &installation::Installation, keep_matching: bool) {
        let mut pools = self.response_slots.lock().await.clone();
        for (id, primary) in self.slots.lock().await.iter() {
            pools.entry(*id).or_insert_with(|| vec![primary.clone()]);
        }
        for (id, pool) in pools {
            for slot in pool {
                let Ok(mut worker) = slot.try_lock() else {
                    continue;
                };
                let Some(backend) = worker.as_ref() else {
                    continue;
                };
                // A manual repair may have started newer hosts since this check.
                if backend.installation.prepared_at.as_u64() > observed.prepared_at.as_u64()
                    || (keep_matching && backend.installation.same_runtime(observed))
                    || self.require_no_login(id).is_err()
                    || backend.response_activity.try_write().is_err()
                {
                    continue;
                }
                if let Err(error) = super::warm::stop_owned(&mut worker).await {
                    crate::service_log::event!(
                        "outdated_worker_cleanup_failed: {id} {}",
                        error.code
                    );
                }
            }
        }
    }

    async fn worker_slots(&self, id: Uuid) -> Vec<Slot> {
        let mut slots = self
            .response_slots
            .lock()
            .await
            .get(&id)
            .cloned()
            .unwrap_or_default();
        if let Some(slot) = self.slots.lock().await.get(&id).cloned() {
            slots.push(slot);
        }
        slots
    }

    // Do not stop the account: its new B requests and any already leased A
    // turns must be left alone. Standby maintenance retries busy slots.
    pub(crate) async fn retire_idle_native_for_b(&self, id: Uuid) {
        for slot in self.worker_slots(id).await {
            let Ok(mut worker) = slot.try_lock() else {
                continue;
            };
            let Some(backend) = worker.as_ref() else {
                continue;
            };
            if self.official_settings(id).is_none()
                || self.require_no_login(id).is_err()
                || backend.response_activity.try_write().is_err()
            {
                continue;
            }
            if let Err(error) = super::warm::stop_owned(&mut worker).await {
                crate::service_log::event!("transport_worker_cleanup_failed: {id} {}", error.code);
            }
        }
    }

    pub(crate) async fn has_worker(&self, id: uuid::Uuid) -> bool {
        for slot in self.worker_slots(id).await {
            match slot.try_lock() {
                Ok(worker) if worker.is_none() => {}
                _ => return true,
            }
        }
        false
    }
    pub(super) async fn slot(&self, id: uuid::Uuid) -> Result<Slot> {
        if !self.records.lock().await.iter().any(|p| p.id == id) {
            return Err(Error::new("NOT_FOUND", "账户不存在。"));
        }
        Ok(self
            .slots
            .lock()
            .await
            .entry(id)
            .or_insert_with(|| Arc::new(Mutex::new(None)))
            .clone())
    }
    pub async fn start(&self, id: uuid::Uuid) -> Result<()> {
        self.start_if_needed(id).await.map(|_| ())
    }
    // Report whether this call actually started an instance while holding its slot.
    pub(crate) async fn start_if_needed(&self, id: uuid::Uuid) -> Result<bool> {
        if self.official_settings(id).is_some() {
            if self.is_siwc(id).await? {
                self.siwc_access(id).await?;
            } else {
                super::oauth::official::account::credential(self, id, None).await?;
            }
            return Ok(false);
        }
        if self.is_api_key(id).await? {
            return Err(Error::new(
                "INVALID_INPUT",
                "API Key 账户无需原生进程，请使用账户启用开关。",
            ));
        }
        if self.is_siwc(id).await? {
            return Err(Error::new("INVALID_INPUT", "SIWC 进程由账户启用开关管理。"));
        }
        let slot = self.slot(id).await?;
        let mut worker = slot.lock().await;
        let installation = installation::read_with_refresh().await?;
        if let Some(backend) = worker.as_ref() {
            if backend.response_worker.lock().unwrap().is_none()
                && backend.alive().await
                && backend.installation.same_runtime(&installation)
            {
                return Ok(false);
            }
            if backend.response_activity.try_write().is_err() {
                return Err(Error::new(
                    "BUSY",
                    "实例仍有运行中的请求或待答工具回调，请完成后再启动或检查实例。",
                ));
            }
            backend.stop().await?;
            *worker = None;
        }
        installation::validate(&installation).await?;
        let directory = self.root.join(id.to_string());
        let native_config = self.source(id).await? == "native-config";
        let home = directory.join("home");
        let backend = Backend::start_with_proxy(
            &installation,
            &directory.join("workspace"),
            if native_config { None } else { Some(&home) },
            !native_config,
            &self.account_proxy(id),
        )
        .await?;
        if !native_config && self.has_binding(id).await? {
            if let Err(error) = self
                .prepare_auth(id, &backend, &directory.join("workspace"))
                .await
            {
                let _ = backend.stop().await;
                return Err(error);
            }
        }
        let backend = Arc::new(backend);
        self.track_client(id, &backend);
        *worker = Some(backend);
        Ok(true)
    }
    pub async fn stop(&self, id: uuid::Uuid) -> Result<()> {
        self.stop_for_maintenance(id).await.map(drop)
    }
    // Credential removal must keep registration closed until the last write.
    pub(super) async fn stop_for_maintenance(&self, id: Uuid) -> Result<super::pool::Stopping> {
        self.cancel_active_login(id).await;
        let primary = self.slot(id).await?;
        let stopping = self.begin_stop(id)?;
        self.catalog_refresh.stop(id).await;
        let mut slots = self
            .response_slots
            .lock()
            .await
            .get(&id)
            .cloned()
            .unwrap_or_default();
        if !slots.iter().any(|slot| Arc::ptr_eq(slot, &primary)) {
            slots.push(primary);
        }
        let mut failure = None;
        // 账户停止要等待全部执行器清理；一个执行器失败也不能跳过其余进程。
        for slot in slots {
            let mut worker = slot.lock().await;
            if let Some(backend) = worker.as_ref() {
                if let Err(error) = backend.stop().await {
                    failure.get_or_insert(error);
                    continue;
                }
            }
            *worker = None;
        }
        failure.map_or(Ok(stopping), Err)
    }
    pub async fn check_native_account(&self, id: uuid::Uuid) -> Result<Value> {
        if self.is_siwc(id).await? {
            return self.check_siwc(id).await;
        }
        if self.official_settings(id).is_some() {
            super::oauth::official::account::credential(self, id, None).await?;
            return Ok(
                json!({"accountId":id,"pid":null,"credentialsLoaded":true,"inferenceDispatched":false}),
            );
        }
        self.start(id).await?;
        let slot = self.slot(id).await?;
        let worker = slot.lock().await;
        let backend = worker
            .as_ref()
            .ok_or_else(|| Error::new("WORKER_STOPPED", "账户实例未运行。"))?;
        let result = backend
            .rpc
            .request("account/read", json!({"refreshToken":false}))
            .await?;
        Ok(
            json!({"accountId":id,"pid":backend.pid,"credentialsLoaded":!result["account"].is_null(),"inferenceDispatched":false}),
        )
    }
    pub(crate) async fn account_count(&self) -> usize {
        self.records.lock().await.len()
    }

    pub(crate) async fn diagnostic_clients(&self) -> Vec<super::RuntimeClient> {
        let ids: Vec<_> = self.records.lock().await.iter().map(|p| p.id).collect();
        futures_util::future::join_all(ids.into_iter().map(|id| self.current_clients(id)))
            .await
            .into_iter()
            .flatten()
            .collect()
    }

    pub async fn list(&self) -> Vec<ProfileView> {
        self.list_selected(None).await.1
    }

    pub(crate) async fn list_selected(
        &self,
        selected: Option<uuid::Uuid>,
    ) -> (usize, Vec<ProfileView>) {
        let include = |id| selected.is_none_or(|target| target == id);
        let (total, records) = {
            let records = self.records.lock().await;
            (
                records.len(),
                records
                    .iter()
                    .filter(|p| include(p.id))
                    .cloned()
                    .collect::<Vec<_>>(),
            )
        };
        let mut slots: std::collections::HashMap<_, _> = self
            .slots
            .lock()
            .await
            .iter()
            .filter(|(id, _)| include(**id))
            .map(|(id, slot)| (*id, slot.clone()))
            .collect();
        for (id, pool) in self.response_slots.lock().await.iter() {
            if !include(*id) {
                continue;
            }
            if let Some(slot) = pool
                .iter()
                .find(|slot| slot.try_lock().is_ok_and(|worker| worker.is_some()))
            {
                slots.insert(*id, slot.clone());
            }
        }
        let generating: std::collections::HashSet<_> = self
            .inference
            .lock()
            .unwrap()
            .active
            .keys()
            .copied()
            .collect();
        let views=futures_util::future::join_all(records.into_iter().map(|profile|{
            let slot=slots.get(&profile.id).cloned();let active=generating.contains(&profile.id);async move{
                let clients = self.current_clients(profile.id).await;
                let mut view=ProfileView{profile,state:"stopped".into(),pid:None,account:None,credential_source:None,plan_type:None,subscription:None,clients,upstream:None};
                if view.profile.source == "api-key" {
                    if let Ok(config) = self.upstream(view.profile.id).await {
                        view.credential_source=config.has_api_key().then(|| "api-key".into());
                        view.upstream=Some(config.view());
                    }
                    view.state=if active {"generating"} else if view.credential_source.is_some() {"ready"} else {"stopped"}.into();
                    return view;
                }
                view.credential_source=self.credential_source(view.profile.id).await.ok().flatten();
                view.subscription=self.subscription_view(view.profile.id);
                // Only read and parse credentials when the subscription lacks a plan.
                view.plan_type = match view.subscription.as_ref().and_then(|s| s["planType"].as_str()) {
                    Some(plan) => Some(plan.to_owned()),
                    None => self.credential_plan_type(view.profile.id).await.ok().flatten(),
                };
                if active {view.state="generating".into();return view;}
                if self.official_settings(view.profile.id).is_some() {
                    if matches!(view.credential_source.as_deref(), Some("managed" | "external" | "native-login")) {
                        view.state = "ready".into();
                    }
                    return view;
                }
                if let Some(slot)=slot{
                    let Ok(worker)=slot.try_lock() else{view.state="starting".into();return view;};
                    if let Some(backend)=worker.as_ref(){view.pid=Some(backend.pid);if !backend.alive().await{view.state="disconnected".into();return view;}
                        if view.profile.source=="native-config" || backend.response_worker.lock().unwrap().is_some() {view.state="ready".into();return view;}
                        match backend.rpc.request_timeout("account/read",json!({"refreshToken":false}),std::time::Duration::from_secs(3)).await{
                            Ok(value)=>{view.state=if value["account"].is_null(){"signed-out"}else{"credentials-loaded"}.into();if !value["account"].is_null(){view.account=Some(json!({"type":value["account"]["type"],"email":value["account"]["email"],"planType":value["account"]["planType"]}));}else{view.plan_type=None;view.subscription=None;self.invalidate_subscription(view.profile.id);}},
                            Err(_)=>view.state="unavailable".into(),
                        }
                    }
                }view
            }
        })).await;
        (total, views)
    }
    pub async fn shutdown(&self) {
        let _ = self.shutdown_checked().await;
    }

    pub(crate) async fn shutdown_checked(&self) -> Result<()> {
        self.cancel_inference();
        let mut failure = None;
        let ids: Vec<_> = self.records.lock().await.iter().map(|p| p.id).collect();
        for id in ids {
            if let Err(error) = self.stop(id).await {
                failure.get_or_insert(error);
            }
        }
        self.catalog_refresh.shutdown().await;
        failure.map_or(Ok(()), Err)
    }
    pub fn cancel_inference(&self) {
        let registry = self.inference.lock().unwrap();
        for cancel in registry
            .active
            .values()
            .chain(registry.retained.values())
            .flat_map(|requests| requests.values())
        {
            cancel.cancel();
        }
    }
    pub(crate) fn register_inference(
        &self,
        id: uuid::Uuid,
        cancel: CancellationToken,
    ) -> Result<InferenceRegistration> {
        self.register_execution(id, cancel, false)
    }
    pub(super) fn register_retained(
        &self,
        id: uuid::Uuid,
        cancel: CancellationToken,
    ) -> Result<InferenceRegistration> {
        self.register_execution(id, cancel, true)
    }
    fn register_execution(
        &self,
        id: uuid::Uuid,
        cancel: CancellationToken,
        retained: bool,
    ) -> Result<InferenceRegistration> {
        let mut registry = self.inference.lock().unwrap();
        if registry.stopping.contains(&id)
            || registry
                .direct_during_switch
                .as_ref()
                .is_some_and(|direct| !direct.contains(&id))
        {
            return Err(Error::new("BUSY", "账户实例正在停止。"));
        }
        let request = uuid::Uuid::new_v4();
        let registrations = if retained {
            &mut registry.retained
        } else {
            &mut registry.active
        };
        registrations.entry(id).or_default().insert(request, cancel);
        Ok(InferenceRegistration {
            owner: self.inference.clone(),
            account: id,
            id: request,
            retained,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(unix, windows))]
    impl Profiles {
        pub(crate) async fn test_native_host(
            &self,
            id: Uuid,
            install: &installation::Installation,
        ) -> Arc<Backend> {
            let mut host = Backend::test_backend();
            host.installation = install.clone();
            host.executable = install.app_server_executable.clone();
            let host = Arc::new(host);
            self.track_client(id, &host);
            *self.slot(id).await.unwrap().lock().await = Some(host.clone());
            host
        }
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn moving_to_b_drains_only_after_the_last_native_lease() {
        let dir = tempfile::tempdir().unwrap();
        let profiles = Profiles::open(dir.path().join("accounts")).await.unwrap();
        let id = profiles.create("switch").await.unwrap().id;
        let slot = profiles.slot(id).await.unwrap();
        let backend = Arc::new(Backend::test_backend());
        *slot.lock().await = Some(backend.clone());
        let active = backend.response_activity.read().await;
        let mut settings = (**profiles.transport.settings.borrow()).clone();
        settings.enabled = true;
        settings.account_ids = vec![id];
        profiles.transport_settings(Some(settings)).await.unwrap();
        profiles.retire_idle_native_for_b(id).await;
        assert!(backend.alive().await && !profiles.direct_accounts().await.contains(&id));
        drop(active);
        profiles.retire_idle_native_for_b(id).await;
        assert!(!backend.alive().await && profiles.direct_accounts().await.contains(&id));
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn rejected_installation_reaps_standby_after_last_lease_and_retries_failed_stop() {
        use std::sync::atomic::Ordering;
        let dir = tempfile::tempdir().unwrap();
        let profiles = Profiles::open(dir.path().join("accounts")).await.unwrap();
        let id = profiles.create("failed check").await.unwrap().id;
        let slot = profiles.slot(id).await.unwrap();
        let backend = Arc::new(Backend::test_backend());
        let workspace = tempfile::tempdir_in(dir.path()).unwrap();
        let path = workspace.path().to_owned();
        let mut worker = super::super::warm::Worker::new([0; 32], workspace);
        worker.standby = true;
        *backend.response_worker.lock().unwrap() = Some(worker);
        *slot.lock().await = Some(backend.clone());
        let rejected = &backend.installation;

        let locked = slot.lock().await;
        profiles.drain_rejected(rejected).await;
        drop(locked);
        let first = backend.response_activity.read().await;
        let sibling = backend.response_activity.read().await;
        drop(first);
        profiles.drain_rejected(rejected).await;
        assert!(backend.alive().await);
        assert!(
            !backend
                .response_worker
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .retired
        );
        drop(sibling);

        backend.stop_failure.store(true, Ordering::SeqCst);
        profiles.drain_rejected(rejected).await;
        assert!(backend.alive().await && path.exists());
        assert!(slot.lock().await.is_some());
        backend.stop_failure.store(false, Ordering::SeqCst);
        profiles.drain_rejected(rejected).await;
        assert!(!backend.alive().await && !path.exists());
        assert!(slot.lock().await.is_none());
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn shutdown_reports_failed_cleanup_and_continues_with_other_accounts() {
        use std::sync::atomic::Ordering;
        let dir = tempfile::tempdir().unwrap();
        let profiles = Profiles::open(dir.path().join("accounts")).await.unwrap();
        let first = profiles.create("first").await.unwrap().id;
        let second = profiles.create("second").await.unwrap().id;
        let blocked = Arc::new(Backend::test_backend());
        let other = Arc::new(Backend::test_backend());
        blocked.stop_failure.store(true, Ordering::SeqCst);
        *profiles.slot(first).await.unwrap().lock().await = Some(blocked.clone());
        *profiles.slot(second).await.unwrap().lock().await = Some(other.clone());
        assert_eq!(
            profiles.shutdown_checked().await.unwrap_err().code,
            "BACKEND_STOP"
        );
        assert!(!other.alive().await);
        blocked.stop_failure.store(false, Ordering::SeqCst);
        profiles.shutdown_checked().await.unwrap();
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn failed_check_drains_older_hosts_but_spares_a_newer_manual_repair() {
        let dir = tempfile::tempdir().unwrap();
        let profiles = Profiles::open(dir.path().join("accounts")).await.unwrap();
        let id = profiles.create("repair").await.unwrap().id;
        let primary = profiles.slot(id).await.unwrap();
        let old = Arc::new(Backend::test_backend());
        *primary.lock().await = Some(old.clone());
        let mut rejected = old.installation.clone();
        rejected.prepared_at = 2.into();
        rejected.app_server_sha256 = "replacement".into();
        let mut repaired = Backend::test_backend();
        repaired.installation = rejected.clone();
        repaired.installation.prepared_at = 3.into();
        let repaired = Arc::new(repaired);
        let extra = Arc::new(Mutex::new(Some(repaired.clone())));
        profiles
            .response_slots
            .lock()
            .await
            .insert(id, vec![primary, extra]);

        profiles.drain_rejected(&rejected).await;
        assert!(!old.alive().await);
        assert!(repaired.alive().await);
        profiles.drain_outdated(&repaired.installation).await;
        assert!(repaired.alive().await);
        profiles.shutdown().await;
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn upgrade_waits_for_activity_and_skips_locked_or_current_workers() {
        let dir = tempfile::tempdir().unwrap();
        let profiles = Profiles::open(dir.path().join("accounts")).await.unwrap();
        let id = profiles.create("upgrade").await.unwrap().id;
        let slot = profiles.slot(id).await.unwrap();
        let backend = Arc::new(Backend::test_backend());
        *slot.lock().await = Some(backend.clone());
        let mut replacement = backend.installation.clone();
        replacement.prepared_at = 2.into();
        profiles.drain_outdated(&replacement).await;
        assert!(backend.alive().await);
        replacement.app_server_sha256 = "changed".into();
        let locked = slot.lock().await;
        profiles.drain_outdated(&replacement).await;
        drop(locked);
        let active = backend.response_activity.read().await;
        profiles.drain_outdated(&replacement).await;
        assert!(backend.alive().await);
        drop(active);
        profiles.drain_outdated(&replacement).await;
        assert!(!backend.alive().await);
        assert!(slot.lock().await.is_none());
    }

    #[tokio::test]
    async fn forced_switch_cancels_native_registrations_and_preserves_direct_upstreams() {
        let dir = tempfile::tempdir().unwrap();
        let profiles = Profiles::open(dir.path().join("accounts")).await.unwrap();
        let id = profiles.create("runtime change").await.unwrap().id;
        let api = profiles
            .create_with_source("direct", "api-key")
            .await
            .unwrap()
            .id;
        let direct = profiles.direct_accounts().await;
        let cancel = CancellationToken::new();
        let tool = CancellationToken::new();
        let untouched = CancellationToken::new();
        let active = profiles.register_inference(id, cancel.clone()).unwrap();
        let retained = profiles.register_retained(id, tool.clone()).unwrap();
        let api_request = profiles.register_inference(api, untouched.clone()).unwrap();
        // Even a stopped API Key account may have an empty primary slot.
        profiles.slot(api).await.unwrap();
        assert!(
            profiles
                .pause_native(NativeChange::WhenIdle, direct.clone())
                .is_err()
        );
        assert!(!cancel.is_cancelled() && !tool.is_cancelled());
        let pause = profiles
            .pause_native(NativeChange::Force, direct.clone())
            .unwrap();
        assert!(cancel.is_cancelled() && tool.is_cancelled());
        assert!(
            profiles
                .register_inference(id, CancellationToken::new())
                .is_err()
        );
        assert!(
            profiles
                .register_retained(id, CancellationToken::new())
                .is_err()
        );
        assert!(
            profiles
                .register_inference(api, CancellationToken::new())
                .is_ok()
        );
        profiles.stop_native_workers(&direct).await.unwrap();
        assert!(!untouched.is_cancelled());
        drop((active, pause));
        assert!(
            profiles
                .with_no_native_inference(&direct, || Ok(()))
                .is_err()
        );
        assert!(
            profiles
                .pause_native(NativeChange::WhenIdle, direct.clone())
                .is_err()
        );
        drop(retained);
        let _direct_callback = profiles.register_retained(api, untouched.clone()).unwrap();
        profiles
            .with_no_native_inference(&direct, || Ok(()))
            .unwrap();
        assert!(
            profiles
                .pause_native(NativeChange::WhenIdle, direct)
                .is_ok()
        );
        assert!(!untouched.is_cancelled());
        drop(api_request);
    }

    #[tokio::test]
    async fn restart_detects_busy_workers_without_waiting_for_the_slot_lock() {
        let dir = tempfile::tempdir().unwrap();
        let profiles = Profiles::open(dir.path().join("accounts")).await.unwrap();
        let id = profiles.create("busy worker").await.unwrap().id;
        let slot = profiles.slot(id).await.unwrap();
        let guard = slot.lock().await;
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(100),
                profiles.has_worker(id)
            )
            .await
            .unwrap()
        );
        drop(guard);
        assert!(!profiles.has_worker(id).await);
    }
}

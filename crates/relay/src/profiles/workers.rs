//! Per-account worker slots, status, cancellation and service shutdown.

use super::{InferenceRegistration, ProfileView, Profiles, Slot};
use crate::{
    backend::Backend,
    error::{Error, Result},
    installation,
};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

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

    /// Used only for the short synchronous installation publication/removal step.
    /// Pending client tool callbacks retain a registration even after HTTP completes.
    pub(crate) fn with_no_inference<T>(&self, apply: impl FnOnce() -> Result<T>) -> Result<T> {
        let registry = self.inference.lock().unwrap();
        if !registry.active.is_empty() || !registry.retained.is_empty() {
            return Err(Error::new(
                "BUSY",
                "仍有请求或工具回调在进行，版本已保留，请完成后再启用或删除。",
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
                    eprintln!("outdated_worker_cleanup_failed: {id} {}", error.code);
                }
            }
        }
    }

    pub(crate) async fn has_worker(&self, id: uuid::Uuid) -> bool {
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
        for slot in slots {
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
        if self.is_api_key(id).await? {
            return Err(Error::new(
                "INVALID_INPUT",
                "API Key 账户无需原生进程，请使用账户启用开关。",
            ));
        }
        let slot = self.slot(id).await?;
        let mut worker = slot.lock().await;
        let installation = installation::read_with_refresh().await?;
        if let Some(backend) = worker.as_ref() {
            if backend.response_worker.lock().unwrap().is_none()
                && backend.alive().await
                && backend.installation.same_runtime(&installation)
            {
                return Ok(());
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
        Ok(())
    }
    pub async fn stop(&self, id: uuid::Uuid) -> Result<()> {
        self.cancel_active_login(id).await;
        let primary = self.slot(id).await?;
        let _stopping = self.begin_stop(id)?;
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
        failure.map_or(Ok(()), Err)
    }
    pub async fn check_native_account(&self, id: uuid::Uuid) -> Result<Value> {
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
                    view.upstream=self.upstream(view.profile.id).await.ok().map(|c|c.view());
                    view.credential_source=Some("api-key".into());
                    view.state=if active {"generating"} else {"ready"}.into();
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
        self.cancel_inference();
        let ids: Vec<_> = self.records.lock().await.iter().map(|p| p.id).collect();
        for id in ids {
            let _ = self.stop(id).await;
        }
        self.catalog_refresh.shutdown().await;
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
        if registry.stopping.contains(&id) {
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
    async fn runtime_changes_wait_for_active_and_retained_registrations() {
        let dir = tempfile::tempdir().unwrap();
        let profiles = Profiles::open(dir.path().join("accounts")).await.unwrap();
        let id = profiles.create("runtime change").await.unwrap().id;
        let active = profiles
            .register_inference(id, CancellationToken::new())
            .unwrap();
        let retained = profiles
            .register_retained(id, CancellationToken::new())
            .unwrap();
        assert_eq!(
            profiles.with_no_inference(|| Ok(())).unwrap_err().code,
            "BUSY"
        );
        drop(active);
        assert_eq!(
            profiles.with_no_inference(|| Ok(())).unwrap_err().code,
            "BUSY"
        );
        drop(retained);
        profiles.with_no_inference(|| Ok(())).unwrap();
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

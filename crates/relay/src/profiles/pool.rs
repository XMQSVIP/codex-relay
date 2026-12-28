//! 账户内有界进程池。普通 Responses 共享进程，原生长会话与临时认证进程独占槽位。
use super::{InferenceRegistry, Profiles, Slot};
use crate::{
    backend::Backend,
    error::{Error, Result},
};
use futures_util::{StreamExt, future::BoxFuture, stream::FuturesUnordered};
use std::sync::{Arc, Mutex as SyncMutex};
use tokio::sync::{Mutex, OwnedMutexGuard};
use uuid::Uuid;

type WorkerGuard = OwnedMutexGuard<Option<Arc<Backend>>>;

#[derive(Default)]
struct SlotWait {
    ready: Option<WorkerGuard>,
    pending: FuturesUnordered<BoxFuture<'static, Option<WorkerGuard>>>,
}

impl SlotWait {
    async fn pool<'a, T>(&mut self, pools: &'a Mutex<T>) -> tokio::sync::MutexGuard<'a, T> {
        if let Ok(guard) = pools.try_lock() {
            return guard;
        }
        // Never wait on the pool while owning a slot.
        self.ready = None;
        pools.lock().await
    }

    fn try_slot(&mut self, slot: &Slot) -> Option<WorkerGuard> {
        if self
            .ready
            .as_ref()
            .is_some_and(|guard| Arc::ptr_eq(WorkerGuard::mutex(guard), slot))
        {
            return self.ready.take();
        }
        if let Ok(worker) = slot.clone().try_lock_owned() {
            return Some(worker);
        }
        let slot = slot.clone();
        self.pending
            .push(Box::pin(async move { Some(slot.lock_owned().await) }));
        None
    }

    fn busy(&self, backend: &Backend) -> bool {
        // Subscribe before probing. A queued writer would block tool continuations.
        let released = backend.response_activity.changed();
        if backend.response_activity.try_write().is_ok() {
            return false;
        }
        self.pending.push(Box::pin(async move {
            released.await;
            None
        }));
        true
    }

    async fn wait(&mut self) {
        // Retain the winning guard for the rescan. Dropping it and then calling
        // try_lock can pass the slot between queued waiters without making progress.
        self.ready = None;
        self.ready = self.pending.next().await.flatten();
        self.pending.clear();
    }
}

pub(super) struct Stopping {
    registry: Arc<SyncMutex<InferenceRegistry>>,
    account: Uuid,
}
impl Drop for Stopping {
    fn drop(&mut self) {
        self.registry.lock().unwrap().stopping.remove(&self.account);
    }
}

impl Profiles {
    pub(super) async fn response_preparation(&self, account: Uuid) -> OwnedMutexGuard<()> {
        let gate = self
            .response_preparations
            .lock()
            .await
            .entry(account)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone();
        gate.lock_owned().await
    }
    /// Process selection is serialized only for preparation. In-flight Responses
    /// share a compatible process and hold their own activity lease afterwards.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn shared_response_slot(
        &self,
        account: Uuid,
        limit: usize,
        key: &[u8; 32],
        bytes: usize,
        plans: Option<&std::collections::HashMap<u32, super::resources::Offer>>,
        installation: &crate::installation::Installation,
        continuation: impl Fn(&Backend) -> Result<bool>,
    ) -> Result<(Slot, OwnedMutexGuard<Option<Arc<Backend>>>)> {
        let primary = self.slot(account).await?;
        let mut waiting = SlotWait::default();
        loop {
            let mut pools = waiting.pool(&self.response_slots).await;
            let pool = pools
                .entry(account)
                .or_insert_with(|| vec![primary.clone()]);
            let reuse_only = crate::installation::reuse_only(installation);
            let mut compatible = None;
            let mut idle = None;
            for slot in pool.iter() {
                let Some(worker) = waiting.try_slot(slot) else {
                    continue;
                };
                if let Some(backend) = worker.as_ref() {
                    if reuse_only && backend.installation != *installation {
                        continue;
                    }
                    let continues = backend
                        .response_worker
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|state| {
                            plans.and_then(|p| p.get(&backend.pid)).map_or_else(
                                || state.accepts_continuation(key, bytes),
                                |p| state.accepts_plan(key, p.thread.as_deref(), p.bytes),
                            )
                        });
                    if continues && continuation(backend)? {
                        return Ok((slot.clone(), worker));
                    }
                    let accepts = backend
                        .response_worker
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|state| {
                            plans.and_then(|p| p.get(&backend.pid)).map_or_else(
                                || state.accepts(key, bytes),
                                |p| state.accepts_plan(key, p.thread.as_deref(), p.bytes),
                            )
                        });
                    if accepts {
                        if continuation(backend)? {
                            return Ok((slot.clone(), worker));
                        }
                        if compatible.is_none() {
                            compatible = Some((slot.clone(), worker));
                        }
                        continue;
                    }
                    if waiting.busy(backend) {
                        continue;
                    }
                }
                if idle.is_none() {
                    idle = Some((slot.clone(), worker));
                }
            }
            if let Some(slot) = compatible {
                return Ok(slot);
            }
            // Never displace another host or cancel a parked turn when no
            // replacement can be launched during installation recovery.
            crate::installation::check_worker(installation, None)?;
            if let Some(slot) = idle {
                return Ok(slot);
            }
            if pool.len() < limit {
                let slot = Arc::new(Mutex::new(None));
                let worker = slot.clone().lock_owned().await;
                pool.push(slot.clone());
                return Ok((slot, worker));
            }
            drop(pools);
            // Retained callbacks must not occupy every generation until their TTL.
            // Cancel waiting work under resource pressure; active siblings keep their leases.
            self.continuations.cancel_oldest(account)?;
            waiting.wait().await;
        }
    }

    pub(super) fn begin_stop(&self, account: Uuid) -> Result<Stopping> {
        let mut registry = self.inference.lock().unwrap();
        if !registry.stopping.insert(account) {
            return Err(Error::new("BUSY", "账户实例正在停止。"));
        }
        if let Some(requests) = registry.active.get(&account) {
            for token in requests.values() {
                token.cancel();
            }
        }
        if let Some(requests) = registry.retained.get(&account) {
            for token in requests.values() {
                token.cancel();
            }
        }
        self.official_pool.retire(account);
        Ok(Stopping {
            registry: self.inference.clone(),
            account,
        })
    }

    pub(super) async fn response_slot(
        &self,
        account: Uuid,
        limit: usize,
        continuation: impl Fn(&Backend) -> Result<bool>,
    ) -> Result<(Slot, OwnedMutexGuard<Option<Arc<Backend>>>)> {
        let primary = self.slot(account).await?;
        let mut waiting = SlotWait::default();
        loop {
            let mut pools = waiting.pool(&self.response_slots).await;
            let pool = pools
                .entry(account)
                .or_insert_with(|| vec![primary.clone()]);
            let mut fallback = None;
            let mut empty = None;
            // Shared requests release the slot during execution. Its lock alone
            // does not permit an exclusive caller to stop or replace that host.
            for slot in pool.iter() {
                let Some(worker) = waiting.try_slot(slot) else {
                    continue;
                };
                if let Some(backend) = worker.as_ref() {
                    if waiting.busy(backend) {
                        continue;
                    }
                    if continuation(backend)? {
                        return Ok((slot.clone(), worker));
                    }
                }
                if worker.is_none() && empty.is_none() {
                    empty = Some((slot.clone(), worker));
                } else if fallback.is_none() {
                    fallback = Some((slot.clone(), worker));
                }
            }
            if let Some(slot) = empty {
                return Ok(slot);
            }
            // Preserve other conversations while the bounded pool can grow.
            if pool.len() < limit {
                let slot = Arc::new(Mutex::new(None));
                let worker = slot.clone().try_lock_owned().unwrap();
                pool.push(slot.clone());
                return Ok((slot, worker));
            }
            if let Some(slot) = fallback {
                return Ok(slot);
            }
            drop(pools);
            // Revoke a parked turn under pressure without holding its slot.
            // Cleanup and active siblings must drain before exclusive selection.
            self.continuations.cancel_oldest(account)?;
            waiting.wait().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_util::sync::CancellationToken;

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn missing_binary_only_allows_the_matching_live_worker_until_recovery_or_expiry() {
        use crate::installation::{self, managed::Manager};
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let manager = Manager::open(root.join("managed"), root.join("launch-config.json"));
        let profiles = Profiles::open(root.join("accounts")).await.unwrap();
        let id = profiles.create("runtime outage").await.unwrap().id;
        let slot = profiles.slot(id).await.unwrap();
        let path = root.join("codex");
        std::fs::write(&path, "fixture").unwrap();
        let mut host = Backend::test_backend();
        host.installation.app_server_executable = path.clone();
        host.installation.app_server_sha256 = installation::hash_file(&path).unwrap();
        host.installation.native_client_info = Some(host.client_info.clone());
        let host = Arc::new(host);
        let install = &host.installation;
        let key = [1; 32];
        let mut worker = super::super::warm::Worker::new(key, tempfile::tempdir_in(root).unwrap());
        worker.shared = true;
        worker.standby = true;
        *host.response_worker.lock().unwrap() = Some(worker);
        *slot.lock().await = Some(host.clone());
        installation::check_saved(&manager, install).await.unwrap();
        std::fs::remove_file(&path).unwrap();
        installation::check_saved(&manager, install)
            .await
            .unwrap_err();
        assert!(installation::reuse_only(install));
        profiles.drain_rejected(install).await;
        assert!(host.alive().await);
        assert!(installation::check_worker(install, None).is_err());
        let mut different = install.clone();
        different.prepared_at = 99.into();
        assert!(installation::check_worker(install, Some(&different)).is_err());
        assert!(
            profiles
                .shared_response_slot(id, 2, &[2; 32], 0, None, install, |_| Ok(false))
                .await
                .is_err()
        );
        let (_, selected) = profiles
            .shared_response_slot(id, 2, &key, 0, None, install, |_| Ok(false))
            .await
            .unwrap();
        let reused = selected.as_ref().unwrap();
        assert!(Arc::ptr_eq(reused, &host) && reused.alive().await);
        installation::check_worker(install, Some(&reused.installation)).unwrap();
        drop(selected);

        // External process queries need wall-clock time (notably PowerShell on
        // Windows). Pause only while advancing the installation grace period.
        tokio::time::pause();
        tokio::time::advance(std::time::Duration::from_secs(1800)).await;
        tokio::time::resume();
        assert!(!installation::reuse_only(install));
        assert!(installation::check_worker(install, Some(install)).is_err());
        profiles.drain_rejected(install).await;
        assert!(!host.alive().await);
        std::fs::write(&path, "fixture").unwrap();
        installation::check_saved(&manager, install).await.unwrap();
        installation::check_worker(install, None).unwrap();
        profiles.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn temporary_auth_prefers_a_spare_slot_to_an_idle_shared_process() {
        let directory = tempfile::tempdir().unwrap();
        let profiles = Profiles::open(directory.path().join("accounts"))
            .await
            .unwrap();
        let account = profiles.create("warm account").await.unwrap().id;
        let primary = profiles.slot(account).await.unwrap();
        let host = Arc::new(Backend::test_backend());
        *primary.lock().await = Some(host.clone());
        let (spare, guard) = profiles
            .response_slot(account, 2, |_| Ok(false))
            .await
            .unwrap();
        assert!(guard.is_none() && !Arc::ptr_eq(&spare, &primary));
        drop(guard);
        let (again, guard) = profiles
            .response_slot(account, 2, |_| Ok(false))
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&spare, &again));
        assert!(Arc::ptr_eq(primary.lock().await.as_ref().unwrap(), &host));
        assert!(host.alive().await);
        drop(guard);
        profiles.stop(account).await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exclusive_selection_skips_shared_activity_and_prefers_an_empty_slot() {
        let directory = tempfile::tempdir().unwrap();
        let profiles = Profiles::open(directory.path().join("accounts"))
            .await
            .unwrap();
        let id = profiles.create("mixed pool").await.unwrap().id;
        let shared_slot = profiles.slot(id).await.unwrap();
        let backend = Arc::new(Backend::test_backend());
        *shared_slot.lock().await = Some(backend.clone());
        let activity = backend.response_activity.clone().read_owned().await;
        let empty_slot = Arc::new(Mutex::new(None));
        profiles
            .response_slots
            .lock()
            .await
            .insert(id, vec![shared_slot.clone(), empty_slot.clone()]);
        let (selected, worker) = profiles
            .response_slot(id, 2, |_| {
                panic!("an active host cannot be an exclusive match")
            })
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&selected, &empty_slot));
        assert!(shared_slot.try_lock().is_ok());
        drop(worker);
        drop(activity);
        profiles.stop(id).await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn full_exclusive_pool_wait_is_cancellable_without_locking_shared_host() {
        let directory = tempfile::tempdir().unwrap();
        let profiles = Profiles::open(directory.path().join("accounts"))
            .await
            .unwrap();
        let id = profiles.create("active host").await.unwrap().id;
        let slot = profiles.slot(id).await.unwrap();
        let backend = Arc::new(Backend::test_backend());
        *slot.lock().await = Some(backend.clone());
        let activity = backend.response_activity.clone().read_owned().await;
        let cancel = CancellationToken::new();
        {
            let waiting = async {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {},
                    result = profiles.response_slot(id, 1, |_| Ok(false)) => {
                        drop(result.unwrap());
                        panic!("an active shared host was claimed exclusively");
                    }
                }
            };
            tokio::pin!(waiting);
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(30), &mut waiting)
                    .await
                    .is_err()
            );
            assert!(slot.try_lock().is_ok());
            assert!(profiles.response_slots.try_lock().is_ok());
            cancel.cancel();
            tokio::time::timeout(std::time::Duration::from_secs(1), waiting)
                .await
                .unwrap();
        }
        drop(activity);
        let (selected, worker) = profiles.response_slot(id, 1, |_| Ok(false)).await.unwrap();
        assert!(Arc::ptr_eq(&selected, &slot));
        drop(worker);
        profiles.stop(id).await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exclusive_pressure_releases_slot_while_retained_turn_cleans_up() {
        use crate::{
            operations::ClientAccess,
            responses::{
                Request,
                continuation::{TurnGuard, Waiting},
                reuse::Session,
            },
            rpc::Rpc,
        };
        use serde_json::{Value, json};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let directory = tempfile::tempdir().unwrap();
        let profiles = Arc::new(
            Profiles::open(directory.path().join("accounts"))
                .await
                .unwrap(),
        );
        let id = profiles.create("parked host").await.unwrap().id;
        let slot = profiles.slot(id).await.unwrap();
        let (client, peer) = tokio::io::duplex(4096);
        let (read, write) = tokio::io::split(client);
        let mut backend = Backend::test_backend();
        backend.rpc = Rpc::from_io(read, write);
        let backend = Arc::new(backend);
        *backend.response_worker.lock().unwrap() = Some(super::super::warm::Worker::new(
            [0; 32],
            tempfile::tempdir_in(directory.path()).unwrap(),
        ));
        *slot.lock().await = Some(backend.clone());
        let events = backend.rpc.subscribe_thread("thread");
        let waiting = Waiting::new(TurnGuard::new(
            backend.rpc.clone(),
            "thread".into(),
            "turn".into(),
            events,
            Some(super::super::warm::Activity {
                backend: backend.clone(),
                slot: slot.clone(),
                _guard: backend.response_activity.clone().read_owned().await,
            }),
        ));
        let access = ClientAccess {
            alternatives: vec![],
            group_models: vec![],
            denied_models: vec![],
            key_id: Uuid::new_v4(),
            group_id: Uuid::new_v4(),
            models: vec![],
            fast_mode: false,
        };
        let request = Request::parse(json!({"model":"fixture","input":"test"})).unwrap();
        let session = Session::new(
            "thread".into(),
            directory.path().into(),
            &access,
            &request,
            &request.input,
            &[],
        )
        .unwrap();
        let handoff = super::super::continuations::Handoff::default();
        let provider = serde_json::from_value(json!({"id":"fixture","model":"fixture","baseUrl":"http://127.0.0.1:9/v1","auth":"none","forwardHeaders":[],"requiredHeaders":[],"mcpServers":[]})).unwrap();
        profiles
            .retain_tools(
                id,
                access,
                provider,
                "fixture".into(),
                [0; 32],
                session,
                waiting,
                &handoff,
            )
            .unwrap();
        handoff.publish();
        handoff.finish(true);

        // Failed validation must leave the parked callback and its host intact.
        profiles.drain_rejected(&backend.installation).await;
        assert!(backend.alive().await);

        // Under upgrade pressure an exclusive request must leave a parked turn
        // untouched. Restore the original generation to check ordinary pressure.
        let mut newer = backend.installation.clone();
        newer.app_server_sha256 = "updated".into();
        profiles.drain_outdated(&newer).await;
        assert!(matches!(
            profiles.response_slot(id, 1, |_| Ok(false)).await,
            Err(error) if error.code == "CONCURRENCY_LIMIT"
        ));
        profiles.drain_outdated(&backend.installation).await;

        let (interrupted_tx, interrupted_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(peer);
            let mut lines = BufReader::new(read).lines();
            let interrupt: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(interrupt["method"], "turn/interrupt");
            interrupted_tx.send(()).unwrap();
            release_rx.await.unwrap();
            write.write_all(format!("{}\n{}\n",
                json!({"id":interrupt["id"],"result":{}}),
                json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":"turn","status":"interrupted"}}}),
            ).as_bytes()).await.unwrap();
            while let Some(line) = lines.next_line().await.unwrap() {
                let frame: Value = serde_json::from_str(&line).unwrap();
                write
                    .write_all(format!("{}\n", json!({"id":frame["id"],"result":{}})).as_bytes())
                    .await
                    .unwrap();
            }
        });
        let selected_profiles = profiles.clone();
        let selection = tokio::spawn(async move {
            selected_profiles
                .response_slot(id, 1, |_| Ok(false))
                .await
                .unwrap()
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), interrupted_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(!selection.is_finished());
        assert!(
            slot.try_lock().is_ok(),
            "waiting must not obstruct native cleanup"
        );
        assert!(profiles.response_slots.try_lock().is_ok());
        release_tx.send(()).unwrap();
        let (selected, worker) = tokio::time::timeout(std::time::Duration::from_secs(5), selection)
            .await
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&selected, &slot));
        assert!(backend.response_activity.try_write().is_ok());
        drop(worker);
        profiles.stop(id).await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn slots_are_independent_bounded_and_reusable_after_release() {
        let directory = tempfile::tempdir().unwrap();
        let profiles = Profiles::open(directory.path().join("accounts"))
            .await
            .unwrap();
        let id = profiles.create("pool").await.unwrap().id;
        let (first, guard_a) = profiles.response_slot(id, 2, |_| Ok(false)).await.unwrap();
        let (second, guard_b) = profiles.response_slot(id, 2, |_| Ok(false)).await.unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(10),
                profiles.response_slot(id, 2, |_| Ok(false))
            )
            .await
            .is_err()
        );
        drop(guard_a);
        let (again, guard_c) = profiles.response_slot(id, 2, |_| Ok(false)).await.unwrap();
        assert!(Arc::ptr_eq(&first, &again));
        drop((guard_b, guard_c));
        assert_eq!(profiles.response_slots.lock().await[&id].len(), 2);
        profiles.stop(id).await.unwrap();
        profiles.delete(id).await.unwrap();
        assert!(!profiles.response_slots.lock().await.contains_key(&id));
    }

    #[tokio::test]
    async fn cancellation_and_registration_are_per_request_but_stop_covers_account() {
        let directory = tempfile::tempdir().unwrap();
        let profiles = Profiles::open(directory.path().join("accounts"))
            .await
            .unwrap();
        let id = profiles.create("cancel").await.unwrap().id;
        let a = CancellationToken::new();
        let b = CancellationToken::new();
        let first = profiles.register_inference(id, a.clone()).unwrap();
        let second = profiles.register_inference(id, b.clone()).unwrap();
        let waiting_cancel = CancellationToken::new();
        let retained = profiles
            .register_retained(id, waiting_cancel.clone())
            .unwrap();
        assert_eq!(profiles.inference.lock().unwrap().active[&id].len(), 2);
        a.cancel();
        drop(first);
        assert!(!b.is_cancelled());
        assert_eq!(profiles.inference.lock().unwrap().active[&id].len(), 1);
        let stopping = profiles.begin_stop(id).unwrap();
        assert!(b.is_cancelled());
        assert!(waiting_cancel.is_cancelled());
        assert!(
            profiles
                .register_inference(id, CancellationToken::new())
                .is_err()
        );
        drop(second);
        drop(retained);
        assert!(profiles.inference.lock().unwrap().active.is_empty());
        assert!(profiles.inference.lock().unwrap().retained.is_empty());
        drop(stopping);
        drop(
            profiles
                .register_inference(id, CancellationToken::new())
                .unwrap(),
        );
        assert!(profiles.inference.lock().unwrap().active.is_empty());
    }

    #[tokio::test]
    async fn shared_selection_observes_the_second_slot_before_the_first_unlocks() {
        let directory = tempfile::tempdir().unwrap();
        let profiles = Profiles::open(directory.path().join("accounts"))
            .await
            .unwrap();
        let id = profiles.create("shared selection").await.unwrap().id;
        let (_, first) = profiles.response_slot(id, 2, |_| Ok(false)).await.unwrap();
        let (available, second) = profiles.response_slot(id, 2, |_| Ok(false)).await.unwrap();
        let installation = Backend::test_backend().installation.clone();
        let waiting =
            profiles.shared_response_slot(id, 2, &[1; 32], 0, None, &installation, |_| Ok(false));
        tokio::pin!(waiting);
        assert!(futures_util::poll!(&mut waiting).is_pending());
        drop(second);
        let (slot, guard) = tokio::time::timeout(std::time::Duration::from_secs(1), waiting)
            .await
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&available, &slot));
        drop((first, guard));
    }

    #[tokio::test(start_paused = true)]
    async fn activity_release_wakes_selection_without_blocking_more_readers_or_polling() {
        let directory = tempfile::tempdir().unwrap();
        let profiles = Profiles::open(directory.path().join("accounts"))
            .await
            .unwrap();
        let id = profiles.create("lease release").await.unwrap().id;
        let slot = profiles.slot(id).await.unwrap();
        let backend = Arc::new(Backend::test_backend());
        *slot.lock().await = Some(backend.clone());
        let active = backend.response_activity.clone().read_owned().await;
        let waiting = profiles.response_slot(id, 1, |_| Ok(false));
        tokio::pin!(waiting);
        assert!(futures_util::poll!(&mut waiting).is_pending());
        let sibling = backend.response_activity.clone().try_read_owned().unwrap();
        drop(active);
        assert!(futures_util::poll!(&mut waiting).is_pending());
        drop(sibling);
        assert!(matches!(
            futures_util::poll!(&mut waiting),
            std::task::Poll::Ready(Ok(_))
        ));
    }

    #[tokio::test]
    async fn concurrent_waiters_keep_their_place_on_the_released_slot() {
        let directory = tempfile::tempdir().unwrap();
        let profiles = Profiles::open(directory.path().join("accounts"))
            .await
            .unwrap();
        let id = profiles.create("slot contention").await.unwrap().id;
        let (_, occupied) = profiles.response_slot(id, 1, |_| Ok(false)).await.unwrap();
        let first = profiles.response_slot(id, 1, |_| Ok(false));
        let second = profiles.response_slot(id, 1, |_| Ok(false));
        tokio::pin!(first, second);
        assert!(futures_util::poll!(&mut first).is_pending());
        assert!(futures_util::poll!(&mut second).is_pending());
        drop(occupied);
        let (slot, guard) = tokio::time::timeout(std::time::Duration::from_secs(1), first)
            .await
            .unwrap()
            .unwrap();
        assert!(futures_util::poll!(&mut second).is_pending());
        drop(guard);
        let (next, _) = tokio::time::timeout(std::time::Duration::from_secs(1), second)
            .await
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&slot, &next));
    }

    #[tokio::test]
    async fn cleanup_wait_claims_any_free_slot_instead_of_waiting_for_first_dialogue() {
        let directory = tempfile::tempdir().unwrap();
        let profiles = Profiles::open(directory.path().join("accounts"))
            .await
            .unwrap();
        let id = profiles.create("reaper").await.unwrap().id;
        let (_, first) = profiles.response_slot(id, 2, |_| Ok(false)).await.unwrap();
        let (second_slot, second) = profiles.response_slot(id, 2, |_| Ok(false)).await.unwrap();
        let waiting = profiles.response_slot(id, 2, |_| Ok(false));
        tokio::pin!(waiting);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), &mut waiting)
                .await
                .is_err()
        );
        drop(second);
        let (slot, guard) = tokio::time::timeout(std::time::Duration::from_secs(1), waiting)
            .await
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&slot, &second_slot));
        drop((first, guard));
    }
}

//! Account service activation, independent of the lifetime of its worker.

use super::{AccountPolicy, DESKTOP_ACCOUNT, Inner, Operations};
use crate::{
    error::{Error, Result},
    provider::Provider,
};
use std::{collections::HashSet, sync::Arc};
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum NativeChange {
    Force,
    WhenIdle,
}

impl Inner {
    pub(super) fn native_paused(&self, id: Uuid) -> bool {
        self.direct_during_switch
            .as_ref()
            .is_some_and(|direct| !direct.contains(&id))
    }

    fn has_native_leases(&self, direct: &HashSet<Uuid>) -> bool {
        self.active
            .values()
            .any(|a| a.account.is_some_and(|id| !direct.contains(&id)))
    }

    fn check_native_change(&self, policy: NativeChange, direct: &HashSet<Uuid>) -> Result<()> {
        if self.draining {
            return Err(Error::new(
                "SERVICE_DRAINING",
                "服务正在退出，不能切换原生版本。",
            ));
        }
        if self.direct_during_switch.is_some()
            || (policy == NativeChange::WhenIdle && self.has_native_leases(direct))
        {
            return Err(Error::new("BUSY", "仍有请求、账户维护或版本切换在进行。"));
        }
        Ok(())
    }
}

/// Admission is paused across async cleanup, without holding the scheduling mutex.
pub(crate) struct NativeSwitch<'a> {
    operations: &'a Operations,
    direct: Arc<HashSet<Uuid>>,
}

impl Drop for NativeSwitch<'_> {
    fn drop(&mut self) {
        let mut inner = self.operations.inner.lock().unwrap();
        inner.direct_during_switch = None;
        inner.changed.notify_waiters();
    }
}

impl NativeSwitch<'_> {
    pub(crate) async fn wait_for_cleanup(&self) {
        loop {
            let idle = self.operations.idle.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            if !self
                .operations
                .inner
                .lock()
                .unwrap()
                .has_native_leases(&self.direct)
            {
                return;
            }
            idle.await;
        }
    }

    pub(crate) fn publish<T>(&self, apply: impl FnOnce() -> Result<T>) -> Result<T> {
        let inner = self.operations.inner.lock().unwrap();
        if inner.draining {
            return Err(Error::new(
                "SERVICE_DRAINING",
                "服务正在退出，不能切换原生版本。",
            ));
        }
        if inner.has_native_leases(&self.direct) {
            return Err(Error::new("BUSY", "原生请求尚未清理完成，未切换版本。"));
        }
        apply()
    }
}

impl Operations {
    pub(crate) fn pause_native(
        &self,
        policy: NativeChange,
        direct: Arc<HashSet<Uuid>>,
    ) -> Result<NativeSwitch<'_>> {
        let mut inner = self.inner.lock().unwrap();
        inner.check_native_change(policy, &direct)?;
        inner.direct_during_switch = Some(direct.clone());
        // A soft-affinity waiter may now use an available direct route immediately.
        inner.changed.notify_waiters();
        Ok(NativeSwitch {
            operations: self,
            direct,
        })
    }

    pub(crate) fn with_idle_native_change<T>(
        &self,
        direct: &HashSet<Uuid>,
        apply: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let inner = self.inner.lock().unwrap();
        inner.check_native_change(NativeChange::WhenIdle, direct)?;
        apply()
    }

    fn activation_policy(inner: &Inner, id: Uuid, revision: u64) -> Result<&AccountPolicy> {
        if id == DESKTOP_ACCOUNT {
            return Err(Error::new("INVALID_INPUT", "桌面连接仅用于本机调试。"));
        }
        if inner.draining {
            return Err(Error::new("SERVICE_DRAINING", "服务正在停止，请稍后重试。"));
        }
        if !inner.storage_healthy {
            return Err(Error::new(
                "OPERATIONS_STORAGE",
                "统计存储异常，请检查磁盘并重启服务。",
            ));
        }
        if revision != inner.settings.revision {
            return Err(Error::new(
                "CONFIG_CONFLICT",
                "配置已被其他操作更新，请刷新后重试。",
            ));
        }
        let account = inner
            .settings
            .accounts
            .iter()
            .find(|a| a.id == id)
            .ok_or_else(|| Error::new("NOT_FOUND", "账户不存在。"))?;
        if account.deleting {
            return Err(Error::new("BUSY", "账户正在删除，不能修改启用状态。"));
        }
        Ok(account)
    }

    pub(crate) fn activation_provider(&self, id: Uuid, revision: u64) -> Result<Option<Provider>> {
        let inner = self.inner.lock().unwrap();
        Ok(Self::activation_policy(&inner, id, revision)?.route.clone())
    }

    pub fn set_account_activation(
        &self,
        id: Uuid,
        revision: u64,
        enabled: bool,
        provider: Option<Provider>,
    ) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        Self::activation_policy(&inner, id, revision)?;
        if provider.is_some() && Self::account_busy(&inner, id) {
            return Err(Error::new("BUSY", "账户仍有请求，请结束后再更新接入配置。"));
        }
        let mut next = inner.settings.clone();
        let account = next.accounts.iter_mut().find(|a| a.id == id).unwrap();
        if let Some(provider) = provider {
            account.route = Some(provider);
        }
        if enabled && account.route.is_none() {
            return Err(Error::new("INFERENCE_DISABLED", "请先读取账户接入配置。"));
        }
        account.enabled = enabled;
        Self::save(&mut inner, next, revision)
    }

    pub(crate) fn enabled_route_ids(&self) -> Vec<Uuid> {
        self.inner
            .lock()
            .unwrap()
            .settings
            .accounts
            .iter()
            .filter(|a| a.enabled && a.route.is_some())
            .map(|a| a.id)
            .collect()
    }

    pub(crate) fn account_scheduling_enabled(&self, id: Uuid) -> Result<bool> {
        let inner = self.inner.lock().unwrap();
        inner
            .settings
            .accounts
            .iter()
            .find(|a| a.id == id)
            .map(|a| {
                a.enabled
                    && inner
                        .settings
                        .groups
                        .iter()
                        .any(|g| a.belongs_to(g.id) && g.enabled)
            })
            .ok_or_else(|| Error::new("NOT_FOUND", "账户不存在。"))
    }

    fn account_busy(inner: &Inner, id: Uuid) -> bool {
        inner.active.values().any(|a| a.account == Some(id))
            || inner.pending.iter().any(|p| p.account == Some(id))
    }

    pub(crate) fn require_account_idle(&self, id: Uuid) -> Result<()> {
        if Self::account_busy(&self.inner.lock().unwrap(), id) {
            return Err(Error::new(
                "BUSY",
                "账户仍有执行或排队中的操作，请完成后重试。",
            ));
        }
        Ok(())
    }

    pub(crate) fn disabled_account_idle(&self, id: Uuid) -> bool {
        let inner = self.inner.lock().unwrap();
        inner
            .settings
            .accounts
            .iter()
            .any(|a| a.id == id && !a.enabled && !a.deleting)
            && !Self::account_busy(&inner, id)
    }

    pub(crate) async fn wait_for_disabled_account_idle(&self, id: Uuid) -> bool {
        loop {
            let idle = self.idle.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let inner = self.inner.lock().unwrap();
                if !inner
                    .settings
                    .accounts
                    .iter()
                    .any(|a| a.id == id && !a.enabled && !a.deleting)
                {
                    return false;
                }
                if !Self::account_busy(&inner, id) {
                    return true;
                }
            }
            tokio::select! { _ = notified => {}, _ = idle => {} }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn switch_pauses_native_admission_and_wakes_the_queue_on_release() {
        use futures_util::FutureExt;
        let directory = tempfile::tempdir().unwrap();
        let ops = Operations::open(directory.path()).unwrap();
        let id = Uuid::new_v4();
        let api = Uuid::new_v4();
        ops.register_accounts(&[(id, "native".into()), (api, "direct".into())])
            .unwrap();
        let direct = Arc::new(HashSet::from([api]));
        let lease = ops
            .begin(Some(id), None, "management", "quota_refresh", false)
            .unwrap();
        assert_eq!(
            ops.pause_native(NativeChange::WhenIdle, direct.clone())
                .err()
                .unwrap()
                .code,
            "BUSY"
        );
        assert!(ops.with_idle_native_change(&direct, || Ok(())).is_err());
        let switch = ops
            .pause_native(NativeChange::Force, direct.clone())
            .unwrap();
        assert!(switch.wait_for_cleanup().now_or_never().is_none());
        assert_eq!(switch.publish(|| Ok(())).unwrap_err().code, "BUSY");
        assert_eq!(
            ops.begin(Some(id), None, "management", "subscription_refresh", false)
                .err()
                .unwrap()
                .code,
            "BUSY"
        );
        assert!(
            ops.begin_account_maintenance(id, "management", "auto_start")
                .is_err()
        );
        let queued = ops.acquire(Some(id), None, "inference", "test");
        tokio::pin!(queued);
        assert!(queued.as_mut().now_or_never().is_none());
        let api_lease = ops
            .begin(Some(api), None, "inference", "test", true)
            .unwrap();
        drop(lease);
        assert!(switch.wait_for_cleanup().now_or_never().is_some());
        assert!(queued.as_mut().now_or_never().is_none());
        drop(switch);
        tokio::time::timeout(std::time::Duration::from_secs(1), queued)
            .await
            .unwrap()
            .unwrap()
            .complete(Ok(()))
            .unwrap();
        ops.with_idle_native_change(&direct, || Ok(())).unwrap();
        let switch = ops
            .pause_native(NativeChange::WhenIdle, direct.clone())
            .unwrap();
        switch.publish(|| Ok(())).unwrap();
        drop(api_lease);
        ops.start_shutdown().unwrap();
        assert_eq!(
            switch.publish(|| Ok(())).unwrap_err().code,
            "SERVICE_DRAINING"
        );
        drop(switch);
        for policy in [NativeChange::Force, NativeChange::WhenIdle] {
            assert_eq!(
                ops.pause_native(policy, direct.clone()).err().unwrap().code,
                "SERVICE_DRAINING"
            );
        }
    }

    #[test]
    fn maintenance_keeps_its_capacity_when_the_account_is_resumed() {
        let temp = tempfile::tempdir().unwrap();
        let ops = Operations::open(temp.path()).unwrap();
        let id = Uuid::new_v4();
        ops.register_accounts(&[(id, "maintenance".into())])
            .unwrap();
        let revision = |ops: &Operations| ops.snapshot()["revision"].as_u64().unwrap();
        let provider = Provider {
            execution: Default::default(),
            id: "test".into(),
            model: "test".into(),
            base_url: "http://127.0.0.1:9/v1".into(),
            auth: "none".into(),
            forward_headers: vec![],
            required_headers: vec![],
            mcp_servers: vec![],
        };
        ops.set_inference_route(id, revision(&ops), Some(provider))
            .unwrap();
        ops.set_account_activation(id, revision(&ops), false, None)
            .unwrap();
        let maintenance = ops
            .begin_account_maintenance(id, "diagnostic", "test")
            .unwrap();
        ops.set_account_activation(id, revision(&ops), true, None)
            .unwrap();
        assert_eq!(ops.snapshot()["accounts"][0]["active"], 1);
        assert_eq!(
            ops.begin(Some(id), None, "inference", "responses", true)
                .err()
                .unwrap()
                .code,
            "CONCURRENCY_LIMIT"
        );
        maintenance.complete(Ok(())).unwrap();
        ops.begin(Some(id), None, "inference", "responses", true)
            .unwrap()
            .complete(Ok(()))
            .unwrap();
    }
}

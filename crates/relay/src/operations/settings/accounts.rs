//! Account policies, local connection and pending deletion.
use super::{
    AccountInput, AccountPolicy, DEFAULT_ACCOUNT_CONCURRENCY, DEFAULT_GROUP, DESKTOP_ACCOUNT,
    Inner, Operations, storage,
};
use crate::error::{Error, Result};
use uuid::Uuid;

impl Operations {
    pub(crate) fn set_account_order(&self, revision: u64, ids: &[Uuid]) -> Result<u64> {
        let mut inner = self.inner.lock().unwrap();
        if inner.draining {
            return Err(Error::new("SERVICE_DRAINING", "服务正在退出。"));
        }
        if revision != inner.settings.revision {
            return Err(Error::new(
                "CONFIG_CONFLICT",
                "账户配置已更新，请核对最新顺序后重试。",
            ));
        }
        let mut remaining: std::collections::HashSet<_> = inner
            .settings
            .accounts
            .iter()
            .map(|a| a.id)
            .filter(|id| *id != DESKTOP_ACCOUNT)
            .collect();
        if ids.is_empty()
            || ids.len() != remaining.len()
            || !ids.iter().all(|id| remaining.remove(id))
        {
            return Err(Error::new(
                "INVALID_INPUT",
                "排序必须包含全部账户，每个账户只能出现一次。",
            ));
        }
        if ids != inner.settings.account_order {
            let mut next = inner.settings.clone();
            next.account_order = ids.to_vec();
            Self::save(&mut inner, next, revision)?;
        }
        Ok(inner.settings.revision)
    }

    pub(crate) fn account_policy(&self, id: Uuid) -> Result<AccountPolicy> {
        self.inner
            .lock()
            .unwrap()
            .settings
            .accounts
            .iter()
            .find(|account| account.id == id)
            .cloned()
            .ok_or_else(|| Error::new("NOT_FOUND", "账号不存在。"))
    }

    pub(crate) fn account_concurrency(&self, id: Uuid) -> Result<usize> {
        self.inner
            .lock()
            .unwrap()
            .settings
            .accounts
            .iter()
            .find(|account| account.id == id)
            .map(|account| account.max_concurrency as usize)
            .ok_or_else(|| Error::new("NOT_FOUND", "账户不存在。"))
    }
    pub(crate) fn check_local_connection(
        &self,
        id: Option<Uuid>,
        group: Uuid,
        revision: u64,
        converting: bool,
    ) -> Result<()> {
        let inner = self.inner.lock().unwrap();
        Self::validate_local_connection(&inner, id, group, revision, converting)
    }
    fn validate_local_connection(
        inner: &Inner,
        id: Option<Uuid>,
        group: Uuid,
        revision: u64,
        converting: bool,
    ) -> Result<()> {
        if inner.draining {
            return Err(Error::new("SERVICE_DRAINING", "服务正在停止，请稍后重试。"));
        }
        if !inner.storage_healthy {
            return Err(Error::new(
                "OPERATIONS_STORAGE",
                "统计存储异常，请检查磁盘并重启服务。",
            ));
        }
        if inner.settings.revision != revision {
            return Err(Error::new(
                "CONFIG_CONFLICT",
                "账户或分组设置已更新，请刷新状态后重试。",
            ));
        }
        if !inner
            .settings
            .groups
            .iter()
            .any(|g| g.id == group && g.enabled)
        {
            return Err(Error::new(
                "LOCAL_GROUP_UNAVAILABLE",
                "所选分组已暂停或不存在，请选择启用的分组。",
            ));
        }
        if let Some(id) = id {
            let account = inner
                .settings
                .accounts
                .iter()
                .find(|a| a.id == id)
                .ok_or_else(|| Error::new("NOT_FOUND", "账户不存在。"))?;
            if account.deleting
                || inner.active.values().any(|a| a.account == Some(id))
                || inner.pending.iter().any(|p| p.account == Some(id))
            {
                return Err(Error::new(
                    "BUSY",
                    "账户有运行或排队中的操作，请等待完成后重试。",
                ));
            }
            if converting && (account.route.is_some() || !account.belongs_to(group)) {
                return Err(Error::new(
                    "LOCAL_ACCOUNT_NOT_EMPTY",
                    "只能在原分组中连接尚未配置接入的空账户。",
                ));
            }
        }
        Ok(())
    }
    pub(crate) fn connect_local_route(
        &self,
        id: Uuid,
        group: Uuid,
        revision: u64,
        provider: crate::provider::Provider,
    ) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        Self::validate_local_connection(&inner, Some(id), group, revision, false)?;
        let mut next = inner.settings.clone();
        let account = next.accounts.iter_mut().find(|a| a.id == id).unwrap();
        if !account.belongs_to(group) {
            account.group_ids = vec![group];
        }
        account.enabled = true;
        account.route = Some(provider);
        Self::save(&mut inner, next, revision)
    }

    pub fn register_accounts(&self, accounts: &[(Uuid, String)]) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        let mut next = inner.settings.clone();
        let mut changed = false;
        for (id, name) in accounts {
            if let Some(account) = next.accounts.iter_mut().find(|a| a.id == *id) {
                changed |= account.name != *name;
                account.name = name.clone();
            } else {
                changed = true;
                next.accounts.push(AccountPolicy {
                    id: *id,
                    name: name.clone(),
                    group_ids: vec![DEFAULT_GROUP],
                    enabled: true,
                    max_concurrency: if *id == DESKTOP_ACCOUNT {
                        1
                    } else {
                        DEFAULT_ACCOUNT_CONCURRENCY
                    },
                    proxy: Default::default(),
                    location: Default::default(),
                    route: None,
                    deleting: false,
                    disabled_features: vec![],
                });
            }
        }
        if changed {
            let revision = next.revision;
            Self::save(&mut inner, next, revision)?;
        }
        Ok(())
    }
    pub(crate) fn rename_account(&self, id: Uuid, name: &str) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        let mut next = inner.settings.clone();
        let account = next
            .accounts
            .iter_mut()
            .find(|a| a.id == id)
            .ok_or_else(|| Error::new("NOT_FOUND", "账户不存在。"))?;
        if account.name == name {
            return Ok(());
        }
        account.name = name.into();
        let revision = next.revision;
        Self::save(&mut inner, next, revision)
    }

    pub fn pending_account_deletions(&self) -> Vec<Uuid> {
        self.inner
            .lock()
            .unwrap()
            .settings
            .accounts
            .iter()
            .filter(|a| a.deleting)
            .map(|a| a.id)
            .collect()
    }
    // Persist the intent before touching profile files. Admission and this check
    // share a lock, so no new work can enter between checking and disabling.
    pub fn begin_account_delete(&self, id: Uuid, revision: u64) -> Result<()> {
        if id == DESKTOP_ACCOUNT {
            return Err(Error::new(
                "INVALID_INPUT",
                "桌面共享路由由共享连接管理，请使用停止共享后端。",
            ));
        }
        let mut inner = self.inner.lock().unwrap();
        if inner.active.values().any(|a| a.account == Some(id))
            || inner.pending.iter().any(|p| p.account == Some(id))
        {
            return Err(Error::new(
                "BUSY",
                "账户仍有执行或排队中的请求，请结束或取消后再删除。",
            ));
        }
        let mut next = inner.settings.clone();
        let account = next
            .accounts
            .iter_mut()
            .find(|a| a.id == id)
            .ok_or_else(|| Error::new("NOT_FOUND", "账户不存在。"))?;
        account.deleting = true;
        account.enabled = false;
        account.route = None;
        Self::save(&mut inner, next, revision)?;
        self.locations.invalidate(id, true);
        Ok(())
    }
    pub fn finish_account_delete(&self, id: Uuid) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        let mut next = inner.settings.clone();
        if next.accounts.iter().any(|a| a.id == id && !a.deleting) {
            return Err(Error::new("BUSY", "账户尚未进入删除状态。"));
        }
        next.accounts.retain(|a| a.id != id);
        next.account_order.retain(|&account| account != id);
        let revision = next.revision;
        Self::save_with_cleanup(&mut inner, next, revision, |db| {
            db.execute(
                "DELETE FROM response_history WHERE route IN (SELECT id FROM response_routes WHERE account=?1)",
                [id.to_string()],
            ).map_err(storage)?;
            db.execute(
                "DELETE FROM response_affinities WHERE account=?1",
                [id.to_string()],
            )
            .map_err(storage)?;
            db.execute(
                "DELETE FROM account_subscriptions WHERE account_id=?1",
                [id.to_string()],
            )
            .map_err(storage)?;
            super::super::quota_reset::retire(db, id)?;
            for sql in [
                "DELETE FROM account_quotas WHERE account_id=?1",
                "DELETE FROM native_capabilities WHERE account_id=?1",
            ] {
                db.execute(sql, [id.to_string()]).map_err(storage)?;
            }
            Ok(())
        })?;
        inner.runtime.subscriptions.remove(&id);
        inner.runtime.quotas.remove(&id);
        inner.runtime.catalogs.remove(&id);
        inner.runtime.verified.remove(&id);
        Ok(())
    }

    pub fn set_account(&self, id: Uuid, input: AccountInput) -> Result<()> {
        let groups = vec![input.group_id];
        self.set_account_groups(id, input, groups)
    }
    pub fn set_account_groups(
        &self,
        id: Uuid,
        input: AccountInput,
        mut groups: Vec<Uuid>,
    ) -> Result<()> {
        if !AccountPolicy::valid_concurrency(input.max_concurrency) {
            return Err(Error::new("INVALID_INPUT", "账户并发上限无效。"));
        }
        let mut inner = self.inner.lock().unwrap();
        let mut next = inner.settings.clone();
        if groups.is_empty() || groups.len() > 64 {
            return Err(Error::new(
                "INVALID_INPUT",
                "请选择至少一个分组，最多 64 个。",
            ));
        }
        let mut seen = std::collections::HashSet::new();
        groups.retain(|id| seen.insert(*id));
        if groups
            .iter()
            .any(|id| !next.groups.iter().any(|g| g.id == *id))
        {
            return Err(Error::new("NOT_FOUND", "分组不存在。"));
        }
        let account = next
            .accounts
            .iter_mut()
            .find(|a| a.id == id)
            .ok_or_else(|| Error::new("NOT_FOUND", "账户不存在。"))?;
        if account.deleting {
            return Err(Error::new("BUSY", "账户正在删除，请重试删除以完成清理。"));
        }
        if id == DESKTOP_ACCOUNT && input.max_concurrency != 1 {
            return Err(Error::new(
                "INVALID_INPUT",
                "桌面共享调试连接的并发固定为 1；客户端账户可单独设置。",
            ));
        }
        account.group_ids = groups;
        account.enabled = input.enabled;
        account.max_concurrency = input.max_concurrency;
        Self::save(&mut inner, next, input.revision)
    }
}

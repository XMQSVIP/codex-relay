//! Group lifecycle and atomic batch membership updates.
use super::{DEFAULT_GROUP, DESKTOP_ACCOUNT, Group, GroupInput, Operations, api_keys, valid_name};
use crate::error::{Error, Result};
use uuid::Uuid;

impl Operations {
    pub fn save_group(&self, id: Option<Uuid>, input: GroupInput) -> Result<Uuid> {
        if !valid_name(&input.name) {
            return Err(Error::new("INVALID_INPUT", "分组名称应为 1–60 个字符。"));
        }
        let models = input.models.map(api_keys::normalize_models).transpose()?;
        let denied_models = input
            .denied_models
            .map(api_keys::normalize_models)
            .transpose()?;
        let mut inner = self.inner.lock().unwrap();
        let mut next = inner.settings.clone();
        if next
            .groups
            .iter()
            .any(|g| Some(g.id) != id && g.name.to_lowercase() == input.name.trim().to_lowercase())
        {
            return Err(Error::new("INVALID_INPUT", "分组名称已存在。"));
        }
        let prior = next.groups.iter().find(|g| Some(g.id) == id);
        let group = Group {
            models: models
                .or_else(|| prior.map(|g| g.models.clone()))
                .unwrap_or_default(),
            denied_models: denied_models
                .or_else(|| prior.map(|g| g.denied_models.clone()))
                .unwrap_or_default(),
            id: id.unwrap_or_else(Uuid::new_v4),
            name: input.name.trim().into(),
            enabled: input.enabled,
        };
        let result = group.id;
        if let Some(id) = id {
            let existing = next
                .groups
                .iter_mut()
                .find(|g| g.id == id)
                .ok_or_else(|| Error::new("NOT_FOUND", "分组不存在。"))?;
            *existing = group;
        } else {
            if next.groups.len() >= 64 {
                return Err(Error::new("INVALID_INPUT", "最多建立 64 个分组。"));
            }
            next.groups.push(group);
        }
        Self::save(&mut inner, next, input.revision)?;
        Ok(result)
    }
    pub fn delete_group(&self, id: Uuid, revision: u64) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        let mut next = inner.settings.clone();
        if id == DEFAULT_GROUP
            || next.accounts.iter().any(|a| a.belongs_to(id))
            || inner.active.values().any(|a| a.group == Some(id))
            || inner.pending.iter().any(|p| p.group == Some(id))
        {
            return Err(Error::new(
                "BUSY",
                "默认分组、非空分组或仍有请求的分组不能删除。",
            ));
        }
        if !next.groups.iter().any(|g| g.id == id) {
            return Err(Error::new("NOT_FOUND", "分组不存在。"));
        }
        if api_keys::references_group(&inner.db, id)? {
            return Err(Error::new(
                "BUSY",
                "分组仍绑定未过期的 API Key，请先撤销这些密钥。",
            ));
        }
        next.groups.retain(|g| g.id != id);
        Self::save(&mut inner, next, revision)
    }
    pub(crate) fn update_group_members(
        &self,
        group: Uuid,
        revision: u64,
        add: &[Uuid],
        remove: &[Uuid],
    ) -> Result<()> {
        if !(1..=32).contains(&(add.len() + remove.len())) {
            return Err(Error::new("INVALID_INPUT", "每次请选择 1–32 个账户。"));
        }
        let mut inner = self.inner.lock().unwrap();
        if inner.settings.revision != revision {
            return Err(Error::new(
                "CONFIG_CONFLICT",
                "配置已更新，请重新打开成员管理。",
            ));
        }
        let mut next = inner.settings.clone();
        if !next.groups.iter().any(|g| g.id == group) {
            return Err(Error::new("NOT_FOUND", "分组不存在。"));
        }
        let mut seen = std::collections::HashSet::new();
        for &id in add.iter().chain(remove) {
            if id == DESKTOP_ACCOUNT || !seen.insert(id) {
                return Err(Error::new(
                    "INVALID_INPUT",
                    "不能选择桌面调试连接或重复的账户。",
                ));
            }
            let account = next
                .accounts
                .iter_mut()
                .find(|a| a.id == id)
                .ok_or_else(|| Error::new("NOT_FOUND", "账户不存在。"))?;
            let adding = add.contains(&id);
            if account.belongs_to(group) == adding {
                return Err(Error::new(
                    "CONFIG_CONFLICT",
                    "账户归属已变化，请重新打开成员管理。",
                ));
            }
            if account.deleting {
                return Err(Error::new(
                    "BUSY",
                    &format!("账户“{}”正在删除，无法调整分组。", account.name),
                ));
            }
            if adding {
                account.group_ids.push(group);
            } else {
                if account.group_ids.len() == 1 {
                    return Err(Error::new(
                        "INVALID_INPUT",
                        "账户至少要保留一个分组，请先加入其他分组。",
                    ));
                }
                account.group_ids.retain(|g| *g != group);
            }
        }
        Self::save(&mut inner, next, revision)
    }
}

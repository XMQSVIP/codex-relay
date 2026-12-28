use super::{Operations, storage, valid_name};
use crate::error::{Error, Result};
use crate::provider::valid_model_id;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

mod transfer;
pub use transfer::{ApiKeyBackup, ApiKeyImport, ApiKeyImportResult};

const PREFIX: &str = "cr_";
const KEY_BYTES: usize = 32;
const DAY: u64 = 86_400_000;
// Permanent keys use a sentinel in storage and null in the public API.
const NEVER_EXPIRES: u64 = i64::MAX as u64;
const COLUMNS: &str = "id,name,prefix,
    group_id,models,state,created_at,expires_at,last_authenticated_at,revision,max_concurrency,fast_mode,
    (SELECT json_group_array(group_id ORDER BY priority) FROM api_key_fallbacks WHERE key_id=api_keys.id)";

fn validate_groups(groups: &[super::Group], ids: &[Uuid], retained: &[Uuid]) -> Result<()> {
    if ids.is_empty()
        || ids.len() > groups.len()
        || ids.iter().enumerate().any(|(i, id)| {
            ids[..i].contains(id)
                || !groups
                    .iter()
                    .any(|g| g.id == *id && (g.enabled || retained.contains(id)))
        })
    {
        return Err(Error::new(
            "INVALID_INPUT",
            "请至少选择一个分组，不可重复或添加已暂停的分组。",
        ));
    }
    Ok(())
}

fn write_fallbacks(
    tx: &rusqlite::Transaction<'_>,
    key: Uuid,
    ids: &[Uuid],
) -> rusqlite::Result<()> {
    let key = key.to_string();
    let mut insert = tx.prepare_cached(
        "INSERT INTO api_key_fallbacks(key_id,priority,group_id) VALUES(?1,?2,?3)",
    )?;
    for (i, group) in ids.iter().enumerate().skip(1) {
        insert.execute(params![key, i as i64, group.to_string()])?;
    }
    Ok(())
}

pub(super) fn references_group(db: &Connection, id: Uuid) -> Result<bool> {
    db.query_row("SELECT EXISTS(SELECT 1 FROM api_keys WHERE (group_id=?1 OR id IN (SELECT key_id FROM api_key_fallbacks WHERE group_id=?1)) AND state!='revoked' AND expires_at>?2)",
        params![id.to_string(), crate::now_ms() as i64], |r| r.get(0)).map_err(storage)
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApiKeyCreate {
    pub name: String,
    pub group_ids: Vec<Uuid>,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub denied_models: Vec<String>,
    #[serde(default)]
    pub expires_in_days: Option<u32>,
    #[serde(default)]
    pub max_concurrency: u32,
    #[serde(default)]
    pub fast_mode: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApiKeyConcurrency {
    pub revision: u64,
    pub max_concurrency: u32,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApiKeyGroup {
    pub revision: u64,
    pub group_id: Uuid,
}
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApiKeyUpdate {
    pub revision: u64,
    pub state: Option<String>,
    pub name: Option<String>,
    pub group_ids: Option<Vec<Uuid>>,
    pub models: Option<Vec<String>>,
    pub denied_models: Option<Vec<String>>,
    pub max_concurrency: Option<u32>,
    pub fast_mode: Option<bool>,
}
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiKeyView {
    pub id: Uuid,
    pub name: String,
    pub prefix: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
    pub group_id: Uuid,
    pub group_ids: Vec<Uuid>,
    pub models: Vec<String>,
    pub denied_models: Vec<String>,
    pub state: String,
    pub created_at: u64,
    pub expires_at: Option<u64>,
    pub last_authenticated_at: Option<u64>,
    pub revision: u64,
    pub max_concurrency: u32,
    pub fast_mode: bool,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiKeyCreated {
    pub key: ApiKeyView,
    pub secret: String,
}
#[derive(Debug, Clone)]
pub struct ClientAccess {
    pub key_id: Uuid,
    pub group_id: Uuid,
    pub models: Vec<String>,
    pub group_models: Vec<String>,
    /// Enabled fallback policies in priority order. Empty on a dispatched scope.
    pub alternatives: Vec<ClientAccess>,
    pub denied_models: Vec<String>,
    pub fast_mode: bool,
}
impl ClientAccess {
    /// Freeze the authenticated key policy for this request, not for a connection.
    /// Only the top-level Responses service tier is overridden.
    pub(crate) fn apply_fast_mode(&self, body: &mut serde_json::Value) -> bool {
        if self.fast_mode
            && let Some(object) = body.as_object_mut()
        {
            object.insert("service_tier".into(), serde_json::json!("fast"));
            return true;
        }
        false
    }

    pub(crate) fn scopes(&self) -> impl Iterator<Item = &Self> {
        std::iter::once(self).chain(self.alternatives.iter())
    }
    pub(crate) fn scope(&self, group: Uuid) -> &Self {
        self.scopes()
            .find(|s| s.group_id == group)
            .expect("admitted group is authorized")
    }
    pub(crate) fn narrow(mut self, group: Uuid) -> Self {
        if self.group_id == group {
            self.alternatives.clear();
            self
        } else {
            self.alternatives
                .into_iter()
                .find(|s| s.group_id == group)
                .expect("admitted group is authorized")
        }
    }
    pub fn allows(&self, model: &str) -> bool {
        self.scopes().any(|s| s.allows_here(model))
    }
    pub(crate) fn allows_here(&self, model: &str) -> bool {
        // Keep the allowlists separate. An empty intersection must deny everything.
        (self.models.is_empty() || self.models.iter().any(|id| id == model))
            && (self.group_models.is_empty() || self.group_models.iter().any(|id| id == model))
            && !self.denied_models.iter().any(|id| id == model)
    }
}
// The models column stores an allowlist alone or both lists together.
#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum StoredModels {
    Allow(Vec<String>),
    Lists {
        models: Vec<String>,
        #[serde(rename = "deniedModels")]
        denied_models: Vec<String>,
    },
}
fn encode_models(models: &[String], denied: &[String]) -> Result<String> {
    if denied.is_empty() {
        return Ok(serde_json::to_string(models)?);
    }
    Ok(serde_json::to_string(
        &serde_json::json!({"models": models, "deniedModels": denied}),
    )?)
}
fn decode(row: &Row<'_>) -> rusqlite::Result<ApiKeyView> {
    let invalid = |index| {
        rusqlite::Error::InvalidColumnType(index, "api_key".into(), rusqlite::types::Type::Text)
    };
    let number = |index| -> rusqlite::Result<u64> {
        u64::try_from(row.get::<_, i64>(index)?).map_err(|_| invalid(index))
    };
    let expires_at = number(7)?;
    let state: String = row.get(5)?;
    let (models, denied_models) =
        match serde_json::from_str(&row.get::<_, String>(4)?).map_err(|_| invalid(4))? {
            StoredModels::Allow(models) => (models, vec![]),
            StoredModels::Lists {
                models,
                denied_models,
            } => (models, denied_models),
        };
    let group_id = Uuid::parse_str(&row.get::<_, String>(3)?).map_err(|_| invalid(3))?;
    let mut group_ids = vec![group_id];
    group_ids.extend(
        serde_json::from_str::<Vec<Uuid>>(&row.get::<_, String>(12)?).map_err(|_| invalid(12))?,
    );
    Ok(ApiKeyView {
        id: Uuid::parse_str(&row.get::<_, String>(0)?).map_err(|_| invalid(0))?,
        name: row.get(1)?,
        prefix: row.get(2)?,
        secret: None,
        group_id,
        group_ids,
        models,
        denied_models,
        state: if state != "revoked" && expires_at <= crate::now_ms() {
            "expired".into()
        } else {
            state
        },
        created_at: number(6)?,
        expires_at: (expires_at != NEVER_EXPIRES).then_some(expires_at),
        last_authenticated_at: row
            .get::<_, Option<i64>>(8)?
            .map(|n| u64::try_from(n).map_err(|_| invalid(8)))
            .transpose()?,
        revision: number(9)?,
        max_concurrency: row.get(10)?,
        fast_mode: row.get(11)?,
    })
}
fn invalid_key() -> Error {
    Error::new("INVALID_API_KEY", "API Key 无效、已暂停、已过期或已撤销。")
}

fn generate_secret() -> Result<String> {
    let mut bytes = [0; KEY_BYTES];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| Error::new("KEY_GENERATION_FAILED", "无法生成安全密钥。"))?;
    Ok(format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes)))
}

fn valid_secret(secret: &str) -> bool {
    if !(16..=512).contains(&secret.len()) {
        return false;
    }
    // Validate Bearer syntax without removing padding from the stored credential.
    let token = secret.trim_end_matches('=');
    !token.is_empty()
        && token.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'+' | b'/')
        })
}

// Only called for generated or validated ASCII credentials.
fn key_preview(secret: &str) -> String {
    let head = if secret.len() < 32 { 4 } else { 11 };
    format!("{}…{}", &secret[..head], &secret[secret.len() - 4..])
}
pub(super) fn valid_stored_key(secret: &str, prefix: &str) -> bool {
    valid_secret(secret) && key_preview(secret) == prefix
}
fn valid_model_list(models: &[String]) -> bool {
    models.len() <= 32 && models.iter().all(|model| valid_model_id(model))
}
pub(super) fn normalize_models(mut models: Vec<String>) -> Result<Vec<String>> {
    if !valid_model_list(&models) {
        return Err(Error::new(
            "INVALID_INPUT",
            "模型范围可留空，最多 32 个确切 ID，每个 ID 只能包含英文字母、数字和 -_.:/，长度为 1–128 个字符。",
        ));
    }
    models.sort();
    models.dedup();
    Ok(models)
}
pub(super) fn validate_access(inner: &super::Inner, access: &ClientAccess) -> Result<ApiKeyView> {
    let key = active_key(inner, access.key_id)?;
    let mut authorized = key.group_ids.iter();
    for scope in access.scopes() {
        let group = enabled_group(inner, scope.group_id)?;
        if scope.key_id != key.id
            || !authorized.any(|id| *id == scope.group_id)
            || key.models != scope.models
            || group.models != scope.group_models
            || !key
                .denied_models
                .iter()
                .chain(&group.denied_models)
                .eq(&scope.denied_models)
        {
            return Err(invalid_key());
        }
    }
    Ok(key)
}

fn active_key(inner: &super::Inner, id: Uuid) -> Result<ApiKeyView> {
    let key = inner
        .db
        .prepare_cached(&format!("SELECT {COLUMNS} FROM api_keys WHERE id=?1"))
        .and_then(|mut stmt| stmt.query_row([id.to_string()], decode))
        .optional()
        .map_err(storage)?
        .ok_or_else(invalid_key)?;
    if key.state != "active" || key.expires_at.is_some_and(|at| at <= crate::now_ms()) {
        return Err(invalid_key());
    }
    if inner.draining {
        return Err(Error::new("SERVICE_DRAINING", "服务正在退出。"));
    }
    Ok(key)
}
fn enabled_group(inner: &super::Inner, id: Uuid) -> Result<&super::settings::Group> {
    inner
        .settings
        .groups
        .iter()
        .find(|g| g.id == id && g.enabled)
        .ok_or_else(|| Error::new("API_KEY_GROUP_DISABLED", "授权分组不可用。"))
}
fn access_for(inner: &super::Inner, key: ApiKeyView) -> Result<ClientAccess> {
    let mut scopes = key
        .group_ids
        .iter()
        .filter_map(|id| enabled_group(inner, *id).ok())
        .map(|group| ClientAccess {
            key_id: key.id,
            group_id: group.id,
            models: key.models.clone(),
            group_models: group.models.clone(),
            alternatives: vec![],
            denied_models: key
                .denied_models
                .iter()
                .chain(&group.denied_models)
                .cloned()
                .collect(),
            fast_mode: key.fast_mode,
        });
    let mut access = scopes
        .next()
        .ok_or_else(|| Error::new("API_KEY_GROUP_DISABLED", "授权分组不可用。"))?;
    access.alternatives = scopes.collect();
    Ok(access)
}
// Only parked turns use a fresh authorization snapshot. Queued and running
// requests must still reject changes to the access under which they were admitted.
pub(super) fn current_access(
    inner: &super::Inner,
    id: Uuid,
) -> Result<(ClientAccess, Option<u64>)> {
    let key = active_key(inner, id)?;
    let expiry = key.expires_at;
    Ok((access_for(inner, key)?, expiry))
}
fn wake_key_waiters(inner: &super::Inner, id: Uuid) {
    for pending in &inner.pending {
        if pending
            .client
            .as_ref()
            .is_some_and(|access| access.key_id == id)
        {
            pending.wake.notify_one();
        }
    }
}

impl Operations {
    pub fn revalidate_api_key(&self, access: &ClientAccess) -> Result<()> {
        validate_access(&self.inner.lock().unwrap(), access).map(|_| ())
    }
    pub fn create_api_key(&self, input: ApiKeyCreate) -> Result<ApiKeyCreated> {
        if !valid_name(&input.name)
            || input
                .expires_in_days
                .is_some_and(|days| !(1..=365).contains(&days))
            || input.max_concurrency > 256
        {
            return Err(Error::new(
                "INVALID_INPUT",
                "名称应为 1–60 字符；默认长期有效，指定有效期时为 1–365 天；Key 并发上限为 0–256。",
            ));
        }
        let models = normalize_models(input.models)?;
        let denied_models = normalize_models(input.denied_models)?;
        let mut inner = self.inner.lock().unwrap();
        validate_groups(&inner.settings.groups, &input.group_ids, &[])?;
        let count: i64 = inner
            .db
            .query_row("SELECT COUNT(*) FROM api_keys", [], |r| r.get(0))
            .map_err(storage)?;
        if count >= 1000 {
            return Err(Error::new(
                "INVALID_INPUT",
                "实验版本最多保留 1000 条 API Key 记录。",
            ));
        }
        let secret = generate_secret()?;
        let key = ApiKeyView {
            id: Uuid::new_v4(),
            name: input.name.trim().into(),
            prefix: key_preview(&secret),
            secret: None,
            group_id: input.group_ids[0],
            group_ids: input.group_ids,
            models,
            denied_models,
            state: "active".into(),
            created_at: crate::now_ms(),
            expires_at: input
                .expires_in_days
                .map(|days| crate::now_ms() + u64::from(days) * DAY),
            last_authenticated_at: None,
            revision: 1,
            max_concurrency: input.max_concurrency,
            fast_mode: input.fast_mode,
        };
        let hash = Sha256::digest(secret.as_bytes());
        let encoded = encode_models(&key.models, &key.denied_models)?;
        let saved = (|| {
            let tx = inner.db.transaction()?;
            tx.execute("INSERT INTO api_keys(id,name,prefix,secret_hash,group_id,models,state,created_at,expires_at,revision,max_concurrency,secret,fast_mode) VALUES(?1,?2,?3,?4,?5,?6,'active',?7,?8,1,?9,?10,?11)",
            params![key.id.to_string(), key.name, key.prefix, hash.as_slice(), key.group_id.to_string(), encoded, key.created_at as i64, key.expires_at.unwrap_or(NEVER_EXPIRES) as i64, key.max_concurrency, secret, key.fast_mode])?;
            write_fallbacks(&tx, key.id, &key.group_ids)?;
            tx.commit()
        })();
        if let Err(error) = saved {
            inner.storage_healthy = false;
            return Err(storage(error));
        }
        Ok(ApiKeyCreated { key, secret })
    }
    pub(crate) fn group_key_secret(&self, group: Uuid, key: Uuid, revision: u64) -> Result<String> {
        let inner = self.inner.lock().unwrap();
        inner.db.query_row(
            "SELECT secret FROM api_keys WHERE id=?1 AND (group_id=?2 OR id IN (SELECT key_id FROM api_key_fallbacks WHERE group_id=?2)) AND revision=?3 AND state!='revoked'",
            params![key.to_string(), group.to_string(), revision as i64], |row| row.get(0)
        ).optional().map_err(storage)?.ok_or_else(|| Error::new("CONFIG_CONFLICT","密钥已移出、已删除或已更新，请刷新后重试。"))
    }

    pub(crate) fn group_keys(&self, id: Uuid) -> Result<Vec<ApiKeyView>> {
        let inner = self.inner.lock().unwrap();
        if !inner.settings.groups.iter().any(|g| g.id == id) {
            return Err(Error::new("NOT_FOUND", "分组不存在。"));
        }
        // Return only the masked preview, never the full credential.
        let mut statement = inner.db.prepare(&format!(
            "SELECT {COLUMNS} FROM api_keys WHERE (group_id=?1 OR id IN (SELECT key_id FROM api_key_fallbacks WHERE group_id=?1)) AND state!='revoked' ORDER BY created_at DESC,id DESC"
        )).map_err(storage)?;
        statement
            .query_map([id.to_string()], decode)
            .map_err(storage)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(storage)
    }
    pub(crate) fn key_data_version(&self) -> Result<i64> {
        self.key_db
            .lock()
            .unwrap()
            .pragma_query_value(None, "data_version", |row| row.get(0))
            .map_err(storage)
    }
    pub fn list_api_keys(&self) -> Result<Vec<ApiKeyView>> {
        let db = self.key_db.lock().unwrap();
        let mut statement = db
            .prepare_cached(&format!(
                "SELECT {COLUMNS},secret FROM api_keys WHERE state!='revoked' ORDER BY created_at DESC,id DESC"
            ))
            .map_err(storage)?;
        statement
            .query_map([], |row| {
                let mut key = decode(row)?;
                key.secret = Some(row.get::<_, String>(13)?);
                Ok(key)
            })
            .map_err(storage)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(storage)
    }
    pub fn update_api_key(&self, id: Uuid, input: ApiKeyUpdate) -> Result<ApiKeyView> {
        if input
            .state
            .as_deref()
            .is_some_and(|state| !["active", "paused", "revoked"].contains(&state))
        {
            return Err(Error::new("INVALID_INPUT", "密钥状态无效。"));
        }
        if input.name.as_ref().is_some_and(|name| !valid_name(name))
            || input.max_concurrency.is_some_and(|limit| limit > 256)
        {
            return Err(Error::new(
                "INVALID_INPUT",
                "密钥名称应为 1–60 个可见字符，并发上限应为 0–256 的整数。",
            ));
        }
        let models = input.models.map(normalize_models).transpose()?;
        let denied_models = input.denied_models.map(normalize_models).transpose()?;
        let settings_changed = input.name.is_some()
            || input.group_ids.is_some()
            || models.is_some()
            || denied_models.is_some()
            || input.max_concurrency.is_some()
            || input.fast_mode.is_some();
        if input.state.is_none() && !settings_changed {
            return Err(Error::new("INVALID_INPUT", "请提供需要修改的密钥设置。"));
        }
        let mut inner = self.inner.lock().unwrap();
        let mut key = inner
            .db
            .query_row(
                &format!("SELECT {COLUMNS} FROM api_keys WHERE id=?1"),
                [id.to_string()],
                decode,
            )
            .optional()
            .map_err(storage)?
            .ok_or_else(|| Error::new("NOT_FOUND", "API Key 不存在。"))?;
        if key.state == "revoked" && input.state.as_deref() == Some("revoked") && !settings_changed
        {
            return Ok(key);
        }
        if key.revision != input.revision {
            return Err(Error::new(
                "CONFIG_CONFLICT",
                "密钥设置已变化，请重新打开编辑窗口。",
            ));
        }
        let state = input.state.unwrap_or_else(|| key.state.clone());
        if key.state == "revoked"
            || (key.state == "expired" && (state != "revoked" || settings_changed))
        {
            return Err(Error::new(
                "CONFIG_CONFLICT",
                "已失效的密钥不能编辑或重新启用，请创建新密钥。",
            ));
        }
        let group_ids = input.group_ids.unwrap_or_else(|| key.group_ids.clone());
        let groups_changed = group_ids != key.group_ids;
        if groups_changed {
            validate_groups(&inner.settings.groups, &group_ids, &key.group_ids)?;
        }
        let group_id = group_ids[0];
        let name = input
            .name
            .map(|name| name.trim().to_owned())
            .unwrap_or_else(|| key.name.clone());
        // Omitting models preserves the scope. An explicit empty array clears it.
        let models = models.unwrap_or_else(|| key.models.clone());
        let denied_models = denied_models.unwrap_or_else(|| key.denied_models.clone());
        let max_concurrency = input.max_concurrency.unwrap_or(key.max_concurrency);
        let fast_mode = input.fast_mode.unwrap_or(key.fast_mode);
        if key.state == state
            && key.name == name
            && !groups_changed
            && key.models == models
            && key.denied_models == denied_models
            && key.max_concurrency == max_concurrency
            && key.fast_mode == fast_mode
        {
            return Ok(key);
        }
        // Commit policy changes together without writing the credential or its hash.
        let encoded = encode_models(&models, &denied_models)?;
        let saved = (|| {
            let tx = inner.db.transaction()?;
            tx.execute(
                "UPDATE api_keys SET name=?1,state=?2,group_id=?3,max_concurrency=?4,
             fast_mode=?5,models=?6,revision=revision+1 WHERE id=?7 AND revision=?8",
                params![
                    name,
                    state,
                    group_id.to_string(),
                    max_concurrency,
                    fast_mode,
                    encoded,
                    id.to_string(),
                    input.revision as i64
                ],
            )?;
            if groups_changed {
                tx.execute(
                    "DELETE FROM api_key_fallbacks WHERE key_id=?1",
                    [id.to_string()],
                )?;
                write_fallbacks(&tx, id, &group_ids)?;
                tx.execute(
                    "DELETE FROM response_history WHERE scope IN (SELECT id FROM response_scopes
                     WHERE owner=?1 AND group_id!=?2 AND group_id NOT IN
                     (SELECT group_id FROM api_key_fallbacks WHERE key_id=?1))",
                    params![id.to_string(), group_id.to_string()],
                )?;
                // Reordering grants must not orphan existing responses on retained groups.
                tx.execute(
                    "DELETE FROM response_affinities WHERE owner=?1 AND group_id!=?2
                     AND group_id NOT IN (SELECT group_id FROM api_key_fallbacks WHERE key_id=?1)",
                    params![id.to_string(), group_id.to_string()],
                )?;
            }
            tx.commit()
        })();
        if let Err(error) = saved {
            inner.storage_healthy = false;
            inner.changed.notify_waiters();
            return Err(storage(error));
        }
        if state == "revoked" {
            inner.runtime.scheduling.invalidate_key(id);
        }
        let grants_changed = groups_changed
            || key.state != state
            || key.models != models
            || key.denied_models != denied_models;
        if grants_changed {
            inner.runtime.scheduling.cancel_key_changes(id);
            let _ = inner.route_changes.send(super::RouteChange::Key(id));
        }
        if grants_changed || key.max_concurrency != max_concurrency {
            wake_key_waiters(&inner, id);
        }
        key.name = name;
        key.state = state;
        key.group_id = group_id;
        key.group_ids = group_ids;
        key.models = models;
        key.denied_models = denied_models;
        key.max_concurrency = max_concurrency;
        key.fast_mode = fast_mode;
        key.revision += 1;
        Ok(key)
    }
    pub fn set_api_key_group(&self, id: Uuid, input: ApiKeyGroup) -> Result<ApiKeyView> {
        self.update_api_key(
            id,
            ApiKeyUpdate {
                revision: input.revision,
                group_ids: Some(vec![input.group_id]),
                ..Default::default()
            },
        )
    }
    pub fn delete_api_key(&self, id: Uuid, revision: u64) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        let current: Option<i64> = inner
            .db
            .query_row(
                "SELECT revision FROM api_keys WHERE id=?1",
                [id.to_string()],
                |r| r.get(0),
            )
            .optional()
            .map_err(storage)?;
        let Some(current) = current else {
            return Ok(());
        };
        if u64::try_from(current).ok() != Some(revision) {
            return Err(Error::new("CONFIG_CONFLICT", "密钥已变化，请刷新后重试。"));
        }
        // Request records intentionally retain their key_id for historical statistics.
        if let Err(error) = inner.db.execute(
            "DELETE FROM api_keys WHERE id=?1 AND revision=?2",
            params![id.to_string(), revision as i64],
        ) {
            inner.storage_healthy = false;
            inner.changed.notify_waiters();
            return Err(storage(error));
        }
        let _ = inner.route_changes.send(super::RouteChange::Key(id));
        wake_key_waiters(&inner, id);
        Ok(())
    }
    pub fn set_api_key_concurrency(
        &self,
        id: Uuid,
        input: ApiKeyConcurrency,
    ) -> Result<ApiKeyView> {
        if input.max_concurrency > 256 {
            return Err(Error::new(
                "INVALID_INPUT",
                "Key 并发上限应为 0–256 的整数，0 表示不单独限制调用方并发。",
            ));
        }
        let mut inner = self.inner.lock().unwrap();
        let mut key = inner
            .db
            .query_row(
                &format!("SELECT {COLUMNS} FROM api_keys WHERE id=?1"),
                [id.to_string()],
                decode,
            )
            .optional()
            .map_err(storage)?
            .ok_or_else(|| Error::new("NOT_FOUND", "API Key 不存在。"))?;
        if key.revision != input.revision || !["active", "paused"].contains(&key.state.as_str()) {
            return Err(Error::new(
                "CONFIG_CONFLICT",
                "密钥已变化、过期或撤销，请刷新后重试。",
            ));
        }
        if key.max_concurrency == input.max_concurrency {
            return Ok(key);
        }
        if let Err(error) = inner.db.execute("UPDATE api_keys SET max_concurrency=?1,revision=revision+1 WHERE id=?2 AND revision=?3",
            params![input.max_concurrency, id.to_string(), input.revision as i64]) {
            inner.storage_healthy = false;
            inner.changed.notify_waiters();
            return Err(storage(error));
        }
        if key.max_concurrency != input.max_concurrency {
            wake_key_waiters(&inner, id);
        }
        key.max_concurrency = input.max_concurrency;
        key.revision += 1;
        Ok(key)
    }
    /// No credential cache: revocation, expiry and group pauses affect the next request.
    pub fn authenticate_api_key(&self, secret: &str) -> Result<ClientAccess> {
        if !valid_secret(secret) {
            return Err(invalid_key());
        }
        let hash = Sha256::digest(secret.as_bytes());
        let mut inner = self.inner.lock().unwrap();
        let key = inner
            .db
            .query_row(
                &format!("SELECT {COLUMNS} FROM api_keys WHERE secret_hash=?1"),
                [hash.as_slice()],
                decode,
            )
            .optional()
            .map_err(storage)?
            .ok_or_else(invalid_key)?;
        if key.state != "active" {
            return Err(invalid_key());
        }
        let last_authenticated_at = key.last_authenticated_at;
        let access = access_for(&inner, key)?;
        if inner.draining {
            return Err(Error::new("SERVICE_DRAINING", "服务正在停止。"));
        }
        let now = crate::now_ms();
        // Coalesce metadata writes without caching permission decisions.
        if last_authenticated_at.is_none_or(|last| now.saturating_sub(last) >= 60_000) {
            if let Err(error) = inner.db.execute(
                "UPDATE api_keys SET last_authenticated_at=?1 WHERE id=?2",
                params![now as i64, access.key_id.to_string()],
            ) {
                inner.storage_healthy = false;
                return Err(storage(error));
            }
        }
        Ok(access)
    }
}

#[cfg(test)]
mod fast_mode_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn forced_fast_tier_overrides_only_the_top_level_and_reaches_native_turns() {
        let mut access = ClientAccess {
            alternatives: vec![],
            group_models: vec![],
            denied_models: vec![],
            key_id: Uuid::nil(),
            group_id: Uuid::nil(),
            models: vec![],
            fast_mode: true,
        };
        for tier in [
            None,
            Some(json!(null)),
            Some(json!("default")),
            Some(json!("auto")),
            Some(json!("flex")),
            Some(json!("priority")),
            Some(json!("fast")),
        ] {
            let mut body = json!({"model":"m","input":"hello","metadata":{"service_tier":"flex"},"reasoning":{"effort":"high"}});
            if let Some(tier) = tier {
                body["service_tier"] = tier;
            }
            let original = body.clone();
            access.fast_mode = false;
            assert!(!access.apply_fast_mode(&mut body));
            assert_eq!(body, original);
            access.fast_mode = true;
            assert!(access.apply_fast_mode(&mut body));
            assert_eq!(body["service_tier"], "fast");
            assert_eq!(body["metadata"], original["metadata"]);
            let request = crate::responses::Request::parse(body).unwrap();
            let mut turn = json!({});
            request.apply_turn(&mut turn);
            assert_eq!(
                turn[if crate::native_cache::enabled() {
                    "serviceTierForTurn"
                } else {
                    "serviceTier"
                }],
                "priority"
            );
            assert_eq!(turn["effort"], "high");
        }
    }
}

#[cfg(test)]
mod group_copy_tests {
    use super::*;
    #[test]
    fn copy_checks_group_revision_and_revocation() {
        let dir = tempfile::tempdir().unwrap();
        let ops = Operations::open(dir.path()).unwrap();
        let group = super::super::DEFAULT_GROUP;
        let created = ops
            .create_api_key(
                serde_json::from_value(serde_json::json!({"name":"test","groupIds":[group]}))
                    .unwrap(),
            )
            .unwrap();
        let id = created.key.id;
        assert_eq!(ops.group_key_secret(group, id, 1).unwrap(), created.secret);
        assert!(ops.group_key_secret(Uuid::new_v4(), id, 1).is_err());
        assert!(ops.group_key_secret(group, id, 2).is_err());
        let revoked = ops
            .update_api_key(
                id,
                ApiKeyUpdate {
                    revision: 1,
                    state: Some("revoked".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(ops.group_key_secret(group, id, revoked.revision).is_err());
    }
}

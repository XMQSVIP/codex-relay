use super::replay::Replay;
use crate::{
    error::{Error, Result},
    operations::ClientAccess,
};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};
use uuid::Uuid;
mod disk;
const TTL: Duration = Duration::from_secs(3600);
const MAX_ENTRY_BYTES: usize = 96 * 1024 * 1024;
const MAX_BYTES: usize = 128 * 1024 * 1024;
type AffinityKey = (Uuid, String, String);
type Affinities = HashMap<AffinityKey, (Binding, Instant)>;
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct Binding {
    pub account: Uuid,
    pub model: String,
    pub provider: [u8; 32],
}

#[derive(Clone)]
pub(super) struct Continuation {
    pub history: Vec<Value>,
    pub binding: Option<Binding>,
}
pub(super) struct Stored {
    // B steers interleave earlier model outputs and user messages in history.
    output_prefix: usize,
    owner: Uuid,
    history: Vec<Arc<Vec<Value>>>,
    response: Value,
    expires: Instant,
    pending_tool: Option<crate::profiles::continuations::PendingTool>,
    bytes: usize,
    binding: Option<Binding>,
    defaults: Option<Value>,
}
impl Stored {
    fn live(&self) -> bool {
        self.expires > Instant::now()
            || self
                .pending_tool
                .as_ref()
                .is_some_and(|tool| tool.deadline().is_some())
    }

    // Share only unchanged chunks, not the parent entry: its response and
    // defaults must be releasable on eviction. Normalization can rewrite old
    // tool calls, and compaction can replace the entire history.
    fn history_chunks(mut history: Vec<Value>, previous: Option<&Self>) -> Vec<Arc<Vec<Value>>> {
        let mut chunks = Vec::new();
        let mut shared = 0;
        if let Some(previous) = previous {
            for chunk in &previous.history {
                if !history[shared..].starts_with(chunk) {
                    break;
                }
                chunks.push(Arc::clone(chunk));
                shared += chunk.len();
            }
        }
        if shared < history.len() {
            if shared != 0 {
                history = history.split_off(shared);
            }
            chunks.push(Arc::new(history));
        }
        chunks
    }

    // The response already owns its output. Only join the two halves if a
    // client actually asks to replay the transcript.
    fn transcript(&self) -> impl DoubleEndedIterator<Item = &Value> {
        self.history.iter().flat_map(|chunk| chunk.iter()).chain(
            self.response["output"]
                .as_array()
                .and_then(|items| items.get(self.output_prefix..))
                .into_iter()
                .flatten(),
        )
    }

    pub(super) fn last_configuration(&self) -> Option<&Value> {
        self.transcript()
            .rev()
            .find(|item| item["type"] == "configuration_update")
    }

    fn history(&self) -> Vec<Value> {
        self.transcript().cloned().collect()
    }

    pub(super) fn prepare_replay(
        &self,
        frame: &mut Value,
        limit: &super::RequestLimit,
    ) -> Result<()> {
        limit.reserve_replay(self.bytes)?;
        if let Some(defaults) = self.defaults.as_ref().and_then(Value::as_object) {
            for (name, value) in defaults {
                frame
                    .as_object_mut()
                    .unwrap()
                    .entry(name)
                    .or_insert_with(|| value.clone());
            }
        }
        Ok(())
    }
}
#[derive(Default)]
pub struct Store {
    entries: Mutex<HashMap<String, Arc<Stored>>>,
    affinities: Mutex<Affinities>,
    bulk_publication: tokio::sync::Mutex<()>,
    connections: Mutex<Vec<Weak<Store>>>,
    disk: Option<disk::Disk>,
    protected: Mutex<HashMap<String, String>>,
}
fn missing() -> Error {
    Error::new("RESPONSE_NOT_FOUND", "响应不存在、已过期，或不属于此密钥。")
}
pub(super) fn mismatch() -> Error {
    Error::new(
        "RESPONSE_CHAIN_MISMATCH",
        "历史混合了不同账户或路由的响应；请重新开始会话。",
    )
}
impl Store {
    // Only one large direct history at a time should queue for the admission
    // lock. Other writers wait asynchronously, leaving room for short requests
    // and stream revalidation between transactions.
    pub(crate) async fn publication_slot(
        &self,
        fingerprints: usize,
    ) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        if self.disk.is_some() && fingerprints >= 128 {
            Some(self.bulk_publication.lock().await)
        } else {
            None
        }
    }

    pub(super) fn pending_tool_deadline(&self) -> Option<tokio::time::Instant> {
        self.entries
            .lock()
            .unwrap()
            .values()
            .filter_map(|stored| stored.pending_tool.as_ref()?.deadline())
            .max()
    }

    // Reusing a named lane's slot only releases eviction protection. Its
    // history can still be addressed by response ID until normal eviction.
    pub(super) fn unpin_lane(&self, lane: &str) {
        self.protected
            .lock()
            .unwrap()
            .remove(&format!("stream:{lane}"));
    }

    pub(super) fn pin_latest(&self, lane: Option<&str>, id: &str) {
        let entries = self.entries.lock().unwrap();
        let lane = lane.map_or_else(|| "default".into(), |s| format!("stream:{s}"));
        let mut protected = self.protected.lock().unwrap();
        if entries.contains_key(id) {
            protected.insert(lane, id.into());
        } else {
            protected.remove(&lane);
        }
    }
    pub fn with_persistent_bindings(ops: Arc<crate::operations::Operations>) -> Result<Self> {
        let budget = std::env::var("BRIDGE_RESPONSE_BINDING_BYTES")
            .ok()
            .map(|v| v.parse::<usize>())
            .transpose()
            .map_err(|_| {
                Error::new(
                    "RESPONSE_STORAGE_CONFIG",
                    "BRIDGE_RESPONSE_BINDING_BYTES 必须是字节数。",
                )
            })?
            .unwrap_or(1024 * 1024 * 1024);
        if budget < 1024 * 1024 || budget > i64::MAX as usize {
            return Err(Error::new(
                "RESPONSE_STORAGE_CONFIG",
                "账户绑定存储预算至少为 1 MiB。",
            ));
        }
        Ok(Self {
            disk: Some(disk::Disk {
                ops,
                budget,
                lookups: Default::default(),
            }),
            ..Self::default()
        })
    }
    pub(super) fn renew(
        &self,
        access: &ClientAccess,
        model: &str,
        keys: &[String],
        binding: &Binding,
    ) -> Result<()> {
        if let Some(disk) = &self.disk {
            disk.bindings(access, model, keys, disk::Read::Renew(binding))?;
        }
        Ok(())
    }
    pub fn invalidate_owner(&self, owner: Uuid) {
        self.entries.lock().unwrap().retain(|_, s| s.owner != owner);
        self.affinities
            .lock()
            .unwrap()
            .retain(|(key, _, _), _| *key != owner);
        for cache in self
            .connections
            .lock()
            .unwrap()
            .iter()
            .filter_map(Weak::upgrade)
        {
            cache.invalidate_owner(owner);
        }
    }
    pub fn invalidate_account(&self, account: Uuid) {
        self.entries
            .lock()
            .unwrap()
            .retain(|_, s| s.binding.as_ref().is_none_or(|b| b.account != account));
        self.affinities
            .lock()
            .unwrap()
            .retain(|_, (b, _)| b.account != account);
        for cache in self
            .connections
            .lock()
            .unwrap()
            .iter()
            .filter_map(Weak::upgrade)
        {
            cache.invalidate_account(account);
        }
    }
    pub(super) fn connect_cache(&self, cache: &Arc<Store>) -> Result<()> {
        let mut connections = self.connections.lock().unwrap();
        connections.retain(|cache| cache.strong_count() > 0);
        if connections.len() >= 32 {
            return Err(Error::new(
                "CONCURRENCY_LIMIT",
                "Responses WebSocket 连接已达到 32 个上限。",
            ));
        }
        connections.push(Arc::downgrade(cache));
        Ok(())
    }
    fn item_keys(item: &Value, include_id: bool) -> Vec<String> {
        use sha2::{Digest, Sha256};
        let mut keys = vec![];
        if include_id && let Some(id) = item["id"].as_str() {
            keys.push(format!("id:{}", hex::encode(Sha256::digest(id.as_bytes()))));
        }
        let opaque = item["encrypted_content"]
            .as_str()
            .into_iter()
            .chain(
                item["encrypted_function_args"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str),
            )
            .chain(
                item["content"]
                    .as_array()
                    .into_iter()
                    .chain(item["output"].as_array())
                    .flatten()
                    .filter_map(|p| p["encrypted_content"].as_str()),
            );
        for content in opaque.filter(|s| !s.is_empty()) {
            keys.push(format!(
                "encrypted:{}",
                hex::encode(Sha256::digest(content.as_bytes()))
            ));
        }
        keys
    }
    pub(super) fn history_keys(item: &Value) -> impl Iterator<Item = String> {
        // An accepted replay retires inline ID hints, not the ownership of
        // server-side references to the original output.
        let reference = !matches!(item["type"].as_str(), None | Some("message" | "reasoning"));
        let mut keys = Self::item_keys(item, reference);
        if item["type"] == "item_reference"
            && let Some(id) = keys.first().and_then(|k| k.strip_prefix("id:"))
        {
            keys.push(format!("ref:{id}"));
        }
        keys.into_iter()
    }
    pub(crate) fn routing_keys(history: &[Value]) -> Vec<String> {
        let mut keys: Vec<_> = history.iter().flat_map(Self::history_keys).collect();
        keys.sort_unstable();
        keys.dedup();
        keys
    }
    // Once a direct request has been sent, the relay needs only these digests.
    // Client-supplied plain message ids never establish response ownership.
    pub(crate) fn encrypted_history_keys(history: &[Value]) -> Vec<String> {
        history
            .iter()
            .flat_map(|item| Self::item_keys(item, false))
            .collect()
    }
    pub(super) fn binding_for_history(
        &self,
        access: &ClientAccess,
        model: &str,
        history: &[Value],
    ) -> Result<Option<Binding>> {
        self.binding_for_keys(access, model, &Self::routing_keys(history))
    }

    pub(super) fn binding_for_keys(
        &self,
        access: &ClientAccess,
        model: &str,
        keys: &[String],
    ) -> Result<Option<Binding>> {
        let found = self.lookup(access, model, keys, None)?;
        if found.len() > 1 {
            return Err(mismatch());
        }
        Ok(found.into_iter().next())
    }

    pub(super) fn bindings_for_keys(
        &self,
        access: &ClientAccess,
        model: &str,
        keys: &[String],
        first_lookup: bool,
    ) -> Result<HashSet<Binding>> {
        // A mixed group performs a second validation after admission. Count only
        // the original routing lookup, never a recheck, a renewal or a prewarm.
        if first_lookup
            && !keys.is_empty()
            && let Some(disk) = &self.disk
        {
            let mut hits = vec![false; keys.len()];
            let bindings = disk.bindings(access, model, keys, disk::Read::Trace(&mut hits))?;
            disk.lookups.lock().unwrap().count(keys, &hits);
            if crate::service_log::debug_enabled() {
                crate::service_log::debug(format_args!("{}", disk::lookup_event(keys, &hits)));
            }
            return Ok(bindings);
        }
        self.lookup(access, model, keys, None)
    }

    // Only a projected replay needs exact per-item ownership. Keep the
    // aggregate query for ordinary histories and all renewal checks.
    pub(super) fn lookup(
        &self,
        access: &ClientAccess,
        model: &str,
        keys: &[String],
        mut index: Option<&mut HashMap<String, Binding>>,
    ) -> Result<HashSet<Binding>> {
        if let Some(disk) = &self.disk {
            return disk.bindings(
                access,
                model,
                keys,
                index.map_or(disk::Read::Owners, disk::Read::Index),
            );
        }
        let mut affinities = self.affinities.lock().unwrap();
        affinities.retain(|_, (_, expiry)| *expiry > Instant::now());
        let mut found = HashSet::new();
        for key in keys {
            if let Some((binding, _)) = affinities.get(&(access.key_id, model.into(), key.clone()))
            {
                if let Some(owners) = &mut index {
                    owners.insert(key.clone(), binding.clone());
                }
                if !found.contains(binding) {
                    found.insert(binding.clone());
                }
            }
        }
        Ok(found)
    }
    #[cfg(test)]
    pub(super) fn remember_binding(
        &self,
        access: &ClientAccess,
        response: &Value,
        binding: &Binding,
    ) -> Result<()> {
        self.remember_exchange(access, &[], response, binding)
    }
    #[cfg(test)]
    pub(super) fn remember_exchange(
        &self,
        access: &ClientAccess,
        history: &[Value],
        response: &Value,
        binding: &Binding,
    ) -> Result<()> {
        self.remember_output(
            access,
            super::HistoryInput::encrypted(Self::encrypted_history_keys(history)),
            response,
            binding,
        )
    }

    pub(super) fn remember_output(
        &self,
        access: &ClientAccess,
        input: super::HistoryInput,
        response: &Value,
        binding: &Binding,
    ) -> Result<()> {
        let mut input = input;
        if let Some(plan) = &mut input.replay {
            plan.exclude_unsent(binding.account, &mut input.encrypted);
        }
        let replay = input.replay.as_deref();
        let output = response["output"].as_array().into_iter().flatten();
        let mut keys = input.encrypted;
        if replay.is_some_and(Replay::checkpoint_only) {
            let inputs = std::mem::take(&mut keys);
            // Some compact endpoints echo parts of the input. Keep those IDs
            // and ciphertexts on the original routes, even after success.
            if !response["error"].is_null()
                || !matches!(response["status"].as_str(), None | Some("completed"))
            {
                return Ok(());
            }
            for item in output.filter(|item| {
                matches!(
                    item["type"].as_str(),
                    Some("compaction" | "compaction_summary" | "context_compaction")
                ) && item["encrypted_content"]
                    .as_str()
                    .is_some_and(|v| !v.is_empty())
            }) {
                let fresh = Self::item_keys(item, true);
                if !fresh
                    .iter()
                    .any(|k| k.starts_with("encrypted:") && inputs.binary_search(k).is_ok())
                {
                    keys.extend(fresh);
                }
            }
        } else {
            keys.extend(output.flat_map(|item| Self::item_keys(item, true)));
        }
        if let Some(disk) = &self.disk {
            // Steers and echoed outputs can repeat already accepted inputs.
            keys.sort_unstable();
            keys.dedup();
            return match disk.remember(access, &keys, binding, replay) {
                Err(error) if error.code == "RESPONSE_STORAGE_FULL" => Ok(()),
                result => result,
            };
        }
        let checks = Self::output_checks(&keys, replay);
        let mut affinities = self.affinities.lock().unwrap();
        affinities.retain(|_, (_, expiry)| *expiry > Instant::now());
        // Check both the replay inputs and new opaque outputs before changing
        // anything. A concurrent winner or unrelated collision aborts the batch.
        let replay = replay.and_then(Replay::rebind);
        let inputs = replay.map_or(&[][..], |r| r.keys.as_slice());
        for (key, transferable) in inputs
            .iter()
            .map(|k| (k, true))
            .chain(checks.iter().map(|k| (k, false)))
        {
            if let Some((old, _)) =
                affinities.get(&(access.key_id, binding.model.clone(), key.clone()))
                && old != binding
                && !(transferable && replay.is_some_and(|r| old == &r.original))
            {
                return Err(mismatch());
            }
        }
        if let Some(replay) = replay.filter(|r| &r.original != binding) {
            for key in inputs {
                let entry = (access.key_id, binding.model.clone(), key.clone());
                if affinities
                    .get(&entry)
                    .is_some_and(|(old, _)| old == &replay.original)
                    && let Some(previous) = affinities.remove(&entry)
                    && let Some(id) = key.strip_prefix("id:")
                {
                    affinities.insert((entry.0, entry.1, format!("ref:{id}")), previous);
                }
            }
        }
        for key in keys {
            if affinities.len() >= 4096 {
                if let Some(key) = affinities
                    .iter()
                    .min_by_key(|(_, (_, expiry))| *expiry)
                    .map(|(key, _)| key.clone())
                {
                    affinities.remove(&key);
                }
            }
            affinities.insert(
                (access.key_id, binding.model.clone(), key),
                (binding.clone(), Instant::now() + TTL),
            );
        }
        Ok(())
    }

    // Only original ciphertexts actually submitted for rebinding can move.
    // A new output must not take an omitted item ID or shadow an old reference.
    fn output_checks(keys: &[String], replay: Option<&Replay>) -> Vec<String> {
        let prior = replay.and_then(Replay::rebind);
        let mut checks = Vec::new();
        for key in keys {
            if key.starts_with("encrypted:") {
                if !prior.is_some_and(|r| r.keys.binary_search(key).is_ok()) {
                    checks.push(key.clone());
                }
            } else if replay.is_some()
                && let Some(id) = key.strip_prefix("id:")
            {
                checks.push(key.clone());
                checks.push(format!("ref:{id}"));
            }
        }
        checks
    }
    pub fn snapshot(&self) -> Value {
        if let Some(disk) = &self.disk {
            return disk.snapshot().unwrap_or_else(
                |e| serde_json::json!({"persistent":true,"bodiesStored":false,"error":e.code}),
            );
        }
        let mut entries = self.entries.lock().unwrap();
        entries.retain(|_, v| v.live());
        serde_json::json!({"count":entries.len(),"bytes":entries.values().map(|v|v.bytes).sum::<usize>(),"maxCount":128,"maxBytes":MAX_BYTES,"maxEntryBytes":MAX_ENTRY_BYTES,"ttlSeconds":TTL.as_secs(),"persistent":false})
    }

    pub(super) fn cached(&self, access: &ClientAccess, id: &str) -> Result<Arc<Stored>> {
        if self.disk.is_some() {
            return Err(missing());
        }
        let mut entries = self.entries.lock().unwrap();
        entries.retain(|_, v| v.live());
        let entry = entries
            .get(id)
            .filter(|v| {
                v.owner == access.key_id
                    && access.allows(v.response["model"].as_str().unwrap_or(""))
            })
            .ok_or_else(missing)?;
        // Take only a reference under the cache lock. Cloning a large image
        // history must not block other lanes or account invalidation.
        Ok(Arc::clone(entry))
    }
    pub fn history(&self, access: &ClientAccess, id: &str) -> Result<Vec<Value>> {
        Ok(self.cached(access, id)?.history())
    }
    pub(super) fn continuation(&self, access: &ClientAccess, id: &str) -> Result<Continuation> {
        let e = self.cached(access, id)?;
        Ok(Continuation {
            history: e.history(),
            binding: e.binding.clone(),
        })
    }
    pub(super) fn binding(&self, access: &ClientAccess, id: &str) -> Result<Option<Binding>> {
        Ok(self.cached(access, id)?.binding.clone())
    }
    pub fn get(&self, access: &ClientAccess, id: &str) -> Result<Value> {
        Ok(self.cached(access, id)?.response.clone())
    }
    pub fn delete(&self, access: &ClientAccess, id: &str) -> Result<()> {
        if self.disk.is_some() {
            return Err(missing());
        }
        let mut entries = self.entries.lock().unwrap();
        if !entries.get(id).is_some_and(|e| {
            e.owner == access.key_id
                && e.live()
                && access.allows(e.response["model"].as_str().unwrap_or(""))
        }) {
            return Err(missing());
        }
        entries.remove(id);
        drop(entries);
        // Deleting a stored response also invalidates its copy on every live
        // connection. store=false responses remain connection-only and are not
        // exposed through the HTTP delete endpoint.
        let mut connections = self.connections.lock().unwrap();
        connections.retain(|cache| {
            if let Some(cache) = cache.upgrade() {
                let mut entries = cache.entries.lock().unwrap();
                if entries
                    .get(id)
                    .is_some_and(|entry| entry.owner == access.key_id)
                {
                    entries.remove(id);
                }
                true
            } else {
                false
            }
        });
        Ok(())
    }
    pub fn save(&self, access: &ClientAccess, history: Vec<Value>, response: &Value) -> Result<()> {
        self.save_bound(access, history, response, None, None)
    }
    pub(super) fn save_bound(
        &self,
        access: &ClientAccess,
        history: Vec<Value>,
        response: &Value,
        binding: Option<Binding>,
        defaults: Option<Value>,
    ) -> Result<()> {
        self.save_with_prefix(access, history, response, binding, defaults, 0, None)
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) fn save_with_prefix(
        &self,
        access: &ClientAccess,
        history: Vec<Value>,
        response: &Value,
        binding: Option<Binding>,
        defaults: Option<Value>,
        output_prefix: usize,
        pending_tool: Option<crate::profiles::continuations::PendingTool>,
    ) -> Result<()> {
        if self.disk.is_some() {
            return Err(Error::new(
                "INVALID_INPUT",
                "聊天正文只允许保存在连接内存缓存中。",
            ));
        }
        // Charge each replay its full logical size, regardless of sharing.
        let bytes = crate::media::json_size(&history)?
            + crate::media::json_size(response)?
            + crate::media::json_size(&defaults)?;
        if bytes > MAX_ENTRY_BYTES {
            return Ok(());
        }
        let previous = response["previous_response_id"]
            .as_str()
            .and_then(|id| self.cached(access, id).ok())
            .filter(|entry| {
                entry.binding == binding && entry.response["model"] == response["model"]
            });
        let stored = Stored {
            output_prefix,
            owner: access.key_id,
            history: Stored::history_chunks(history, previous.as_deref()),
            response: response.clone(),
            expires: Instant::now() + TTL,
            pending_tool,
            bytes,
            binding,
            defaults,
        };
        let mut entries = self.entries.lock().unwrap();
        entries.retain(|_, v| v.live());
        let id = response["id"].as_str().ok_or_else(missing)?;
        let mut protected = self.protected.lock().unwrap();
        let mut next_protected = protected.clone();
        if let Some(previous) = response["previous_response_id"].as_str() {
            for pinned in next_protected
                .values_mut()
                .filter(|p| p.as_str() == previous)
            {
                *pinned = id.into();
            }
        }
        let mut count = entries.len() - usize::from(entries.contains_key(id));
        let mut total = entries
            .iter()
            .filter(|(key, _)| key.as_str() != id)
            .map(|(_, e)| e.bytes)
            .sum::<usize>()
            + bytes;
        let mut candidates: Vec<_> = entries
            .iter()
            .filter(|(key, _)| key.as_str() != id && !next_protected.values().any(|p| p == *key))
            .map(|(key, entry)| (key.clone(), entry.bytes, entry.expires))
            .collect();
        candidates.sort_by_key(|(_, _, expiry)| *expiry);
        let mut victims = Vec::new();
        let mut candidates = candidates.into_iter();
        while count >= 128 || total > MAX_BYTES {
            let Some((old, old_bytes, _)) = candidates.next() else {
                return Ok(());
            };
            victims.push(old);
            count -= 1;
            total -= old_bytes;
        }
        for old in victims {
            entries.remove(&old);
        }
        *protected = next_protected;
        entries.insert(id.into(), Arc::new(stored));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn access() -> ClientAccess {
        ClientAccess {
            alternatives: vec![],
            group_models: vec![],
            denied_models: vec![],
            fast_mode: false,
            key_id: Uuid::new_v4(),
            group_id: Uuid::new_v4(),
            models: vec![],
        }
    }

    #[test]
    fn branches_share_history_but_not_parent_entries_or_replay_budgets() {
        let cache = Store::default();
        let access = access();
        let input = json!({"role":"user","content":"hello"});
        let output = json!({"role":"assistant","content":"hi"});
        let root = json!({"id":"root","model":"m","output":[output]});
        cache.save(&access, vec![input.clone()], &root).unwrap();
        let parent = cache.cached(&access, "root").unwrap();
        for id in ["left", "right"] {
            let mut history = cache.history(&access, "root").unwrap();
            history.push(json!({"role":"user","content":id}));
            let response = json!({"id":id,"model":"m","previous_response_id":"root","output":[]});
            let bytes = crate::media::json_size(&history).unwrap()
                + crate::media::json_size(&response).unwrap()
                + crate::media::json_size(&Value::Null).unwrap();
            cache.save(&access, history, &response).unwrap();
            let child = cache.cached(&access, id).unwrap();
            assert!(Arc::ptr_eq(&child.history[0], &parent.history[0]));
            assert_eq!(child.history[1].len(), 2);
            assert_eq!(child.bytes, bytes);
        }
        let weak = Arc::downgrade(&parent);
        drop(parent);
        cache.delete(&access, "root").unwrap();
        assert!(weak.upgrade().is_none());
        for id in ["left", "right"] {
            assert_eq!(
                cache.history(&access, id).unwrap(),
                vec![
                    input.clone(),
                    output.clone(),
                    json!({"role":"user","content":id})
                ]
            );
        }
    }

    #[test]
    fn history_sharing_stays_within_the_key_and_route() {
        let cache = Store::default();
        let owner = access();
        let other = access();
        let route = Binding {
            account: Uuid::new_v4(),
            model: "m".into(),
            provider: [1; 32],
        };
        let another = Binding {
            account: Uuid::new_v4(),
            ..route.clone()
        };
        let input = json!({"role":"user","content":"hello"});
        let root = json!({"id":"root","model":"m","output":[]});
        cache
            .save_bound(
                &owner,
                vec![input.clone()],
                &root,
                Some(route.clone()),
                None,
            )
            .unwrap();
        let parent = cache.cached(&owner, "root").unwrap();
        for (id, client, binding) in [("key", &other, &route), ("account", &owner, &another)] {
            let response = json!({"id":id,"model":"m","previous_response_id":"root","output":[]});
            cache
                .save_bound(
                    client,
                    vec![input.clone()],
                    &response,
                    Some(binding.clone()),
                    None,
                )
                .unwrap();
            let entry = cache.cached(client, id).unwrap();
            assert!(!Arc::ptr_eq(&parent.history[0], &entry.history[0]));
        }
        cache.invalidate_account(route.account);
        assert!(cache.cached(&owner, "root").is_err());
        assert!(cache.cached(&other, "key").is_err());
        assert!(cache.cached(&owner, "account").is_ok());
    }

    #[test]
    fn rewritten_tool_calls_and_compaction_do_not_reuse_stale_history() {
        let cache = Store::default();
        let access = access();
        let input = json!({"type":"local_shell_call","id":"tool"});
        let root = json!({"id":"root","model":"m","output":[]});
        cache.save(&access, vec![input.clone()], &root).unwrap();
        let mut updated = cache.history(&access, "root").unwrap();
        updated.push(json!({"type":"local_shell_call_output","id":"tool","output":"ok"}));
        crate::responses::request::resolve_local_ids(&mut updated).unwrap();
        let next = json!({"id":"next","model":"m","previous_response_id":"root","output":[]});
        cache.save(&access, updated.clone(), &next).unwrap();
        assert_eq!(cache.history(&access, "next").unwrap(), updated);
        assert_eq!(cache.history(&access, "root").unwrap(), vec![input]);

        let item = json!({"type":"compaction","encrypted_content":"opaque"});
        let compact =
            json!({"id":"compact","model":"m","previous_response_id":"next","output":[item]});
        cache.save(&access, vec![], &compact).unwrap();
        assert_eq!(cache.history(&access, "compact").unwrap(), vec![item]);
    }

    #[test]
    fn cached_output_is_stored_once_and_joined_only_on_replay() {
        let cache = Store::default();
        let access = access();
        let input = json!({"role":"user","content":"hello"});
        let response =
            json!({"id":"prev","model":"m","output":[{"role":"assistant","content":"hi"}]});
        let defaults = json!({"model":"m","instructions":"default"});
        cache
            .save_bound(
                &access,
                vec![input.clone()],
                &response,
                None,
                Some(defaults),
            )
            .unwrap();
        let entry = cache.cached(&access, "prev").unwrap();
        assert!(Arc::ptr_eq(&entry, &cache.cached(&access, "prev").unwrap()));
        assert_eq!(entry.history.len(), 1);
        assert_eq!(cache.get(&access, "prev").unwrap(), response);
        assert_eq!(
            cache.history(&access, "prev").unwrap(),
            vec![input, response["output"][0].clone()]
        );
        let mut frame = json!({"instructions":"override"});
        entry
            .prepare_replay(
                &mut frame,
                &crate::responses::RequestMemory::default().begin(1),
            )
            .unwrap();
        assert_eq!(frame, json!({"model":"m","instructions":"override"}));
        let other = ClientAccess {
            key_id: Uuid::new_v4(),
            ..access
        };
        assert!(cache.cached(&other, "prev").is_err());
    }

    #[test]
    fn deletion_invalidates_live_caches_and_closed_connections_release_capacity() {
        let global = Store::default();
        let access = ClientAccess {
            alternatives: vec![],
            group_models: vec![],
            denied_models: vec![],
            fast_mode: false,
            key_id: Uuid::new_v4(),
            group_id: Uuid::new_v4(),
            models: vec![],
        };
        let cache = Arc::new(Store::default());
        global.connect_cache(&cache).unwrap();
        let response = json!({"id":"stored","model":"m","output":[]});
        global.save(&access, vec![], &response).unwrap();
        cache.save(&access, vec![], &response).unwrap();
        global.delete(&access, "stored").unwrap();
        assert!(cache.continuation(&access, "stored").is_err());
        let mut others = vec![];
        for _ in 1..32 {
            let other = Arc::new(Store::default());
            global.connect_cache(&other).unwrap();
            others.push(other);
        }
        assert!(global.connect_cache(&Arc::new(Store::default())).is_err());
        drop(others);
        drop(cache);
        global.connect_cache(&Arc::new(Store::default())).unwrap();
    }
    #[test]
    fn encrypted_history_affinity_is_scoped_and_mixed_accounts_are_rejected() {
        let store = Store::default();
        let access = ClientAccess {
            alternatives: vec![],
            group_models: vec![],
            denied_models: vec![],
            fast_mode: false,
            key_id: Uuid::new_v4(),
            group_id: Uuid::new_v4(),
            models: vec!["m".into()],
        };
        let binding = Binding {
            account: Uuid::new_v4(),
            model: "m".into(),
            provider: [1; 32],
        };
        let item = json!({"type":"compaction","id":"c1","encrypted_content":"opaque"});
        store
            .remember_binding(&access, &json!({"output":[item]}), &binding)
            .unwrap();
        assert_eq!(
            store
                .binding_for_history(&access, "m", std::slice::from_ref(&item))
                .unwrap(),
            Some(binding.clone())
        );
        let nested = json!({"type":"function_call_output","name":"clock","output":[{"type":"encrypted_content","encrypted_content":"opaque"}]});
        assert_eq!(
            store
                .binding_for_history(&access, "m", std::slice::from_ref(&nested))
                .unwrap(),
            Some(binding.clone())
        );
        let unknown = json!({"type":"compaction","encrypted_content":"foreign"});
        assert_eq!(
            store.binding_for_history(&access, "m", &[unknown]).unwrap(),
            None
        );
        let other = ClientAccess {
            fast_mode: false,
            key_id: Uuid::new_v4(),
            ..access.clone()
        };
        assert_eq!(
            store
                .binding_for_history(&other, "m", std::slice::from_ref(&item))
                .unwrap(),
            None
        );
        assert_eq!(
            store
                .binding_for_history(&access, "other", std::slice::from_ref(&item))
                .unwrap(),
            None
        );
        let other_group = ClientAccess {
            group_id: Uuid::new_v4(),
            ..access.clone()
        };
        assert_eq!(
            store
                .binding_for_history(&other_group, "m", std::slice::from_ref(&item))
                .unwrap(),
            Some(binding.clone())
        );
        let second = json!({"type":"reasoning","id":"r2","encrypted_content":"second"});
        store
            .remember_binding(
                &access,
                &json!({"output":[second]}),
                &Binding {
                    account: Uuid::new_v4(),
                    ..binding
                },
            )
            .unwrap();
        assert!(
            store
                .binding_for_history(&access, "m", &[item, second])
                .is_err()
        );
    }
    #[test]
    fn full_text_history_does_not_require_its_original_account_but_item_references_do() {
        let store = Store::default();
        let access = ClientAccess {
            alternatives: vec![],
            group_models: vec![],
            denied_models: vec![],
            fast_mode: false,
            key_id: Uuid::new_v4(),
            group_id: Uuid::new_v4(),
            models: vec![],
        };
        let first = Binding {
            account: Uuid::new_v4(),
            model: "m".into(),
            provider: [1; 32],
        };
        let second = Binding {
            account: Uuid::new_v4(),
            ..first.clone()
        };
        let a = json!({"type":"message","id":"a","role":"assistant","content":[{"type":"output_text","text":"first"}]});
        let b = json!({"type":"message","id":"b","role":"assistant","content":[{"type":"output_text","text":"second"}]});
        store
            .remember_binding(&access, &serde_json::json!({"output":[a]}), &first)
            .unwrap();
        store
            .remember_binding(&access, &serde_json::json!({"output":[b]}), &second)
            .unwrap();
        assert_eq!(
            store.binding_for_history(&access, "m", &[a, b]).unwrap(),
            None
        );
        let call = json!({"type":"function_call","id":"fc","call_id":"call","name":"tool","arguments":"{}"});
        store
            .remember_binding(&access, &json!({"output":[call]}), &first)
            .unwrap();
        assert_eq!(
            store.binding_for_history(&access, "m", &[call]).unwrap(),
            Some(first.clone())
        );
        assert_eq!(
            store
                .binding_for_history(&access, "m", &[json!({"type":"item_reference","id":"a"})])
                .unwrap(),
            Some(first)
        );
    }
    #[test]
    fn a_full_protected_connection_cache_does_not_fail_a_completed_response() {
        let cache = Store::default();
        let access = ClientAccess {
            alternatives: vec![],
            group_models: vec![],
            denied_models: vec![],
            fast_mode: false,
            key_id: Uuid::new_v4(),
            group_id: Uuid::new_v4(),
            models: vec![],
        };
        cache
            .save(
                &access,
                vec![],
                &serde_json::json!({"id":"head","output":[]}),
            )
            .unwrap();
        cache.pin_latest(Some("old"), "head");
        Arc::get_mut(cache.entries.lock().unwrap().get_mut("head").unwrap())
            .unwrap()
            .bytes = MAX_BYTES;
        cache
            .save(
                &access,
                vec![],
                &serde_json::json!({"id":"completed","status":"completed","output":[]}),
            )
            .unwrap();
        assert!(cache.get(&access, "head").is_ok());
        assert!(cache.get(&access, "completed").is_err());
        assert_eq!(
            cache.protected.lock().unwrap().get("stream:old").unwrap(),
            "head"
        );
    }
}

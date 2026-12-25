//! Persist routing fingerprints only; response bodies live in connection caches.
use super::{Binding, Replay, Store, mismatch};
use crate::{
    error::{Error, Result},
    operations::{ClientAccess, Operations},
};
use rusqlite::params;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

const RETENTION_MS: i64 = 30 * 86_400_000;
pub(super) struct Disk {
    pub ops: Arc<Operations>,
    pub budget: usize,
}
fn sql(_: rusqlite::Error) -> Error {
    Error::new("RESPONSE_STORAGE", "账户绑定数据库读写失败。")
}
// Keep the SQL and the number of bound parameters fixed. Drive indexed
// lookups from the supplied digests, even when the owner has many other rows.
const LOOKUP: &str = "SELECT DISTINCT a.binding
    FROM json_each(?4) k CROSS JOIN response_affinities a
    WHERE a.owner=?1 AND a.group_id=?2 AND a.model=?3 AND a.fingerprint=k.value AND a.expires>?5";

const INDEXED: &str = "SELECT a.binding,k.value
    FROM json_each(?4) k CROSS JOIN response_affinities a
    WHERE a.owner=?1 AND a.group_id=?2 AND a.model=?3 AND a.fingerprint=k.value AND a.expires>?5";

impl Disk {
    pub fn bindings(
        &self,
        access: &ClientAccess,
        model: &str,
        keys: &[String],
        renew: Option<&Binding>,
        mut index: Option<&mut HashMap<String, Binding>>,
    ) -> Result<HashSet<Binding>> {
        // Only immutable request data is processed outside the admission lock.
        // Authorization, expiry, conflict checks and renewal share one transaction.
        let digests = serde_json::to_string(keys)?;
        let owner = access.key_id.to_string();
        self.ops.with_response_access(access, model, |tx| {
            let now = crate::now_ms() as i64;
            let mut found = HashSet::new();
            if !keys.is_empty() {
                let mut read = tx
                    .prepare_cached(if index.is_some() { INDEXED } else { LOOKUP })
                    .map_err(sql)?;
                for scope in access.scopes().filter(|s| s.allows_here(model)) {
                    let group = scope.group_id.to_string();
                    let mut rows = read
                        .query(params![owner, group, model, digests, now])
                        .map_err(sql)?;
                    while let Some(row) = rows.next().map_err(sql)? {
                        let encoded: String = row.get(0).map_err(sql)?;
                        let binding: Binding = serde_json::from_str(&encoded)?;
                        if renew.is_some_and(|v| v != &binding) {
                            return Err(mismatch());
                        }
                        if let Some(owners) = &mut index {
                            let key = row.get(1).map_err(sql)?;
                            if owners
                                .insert(key, binding.clone())
                                .is_some_and(|old| old != binding)
                            {
                                return Err(mismatch());
                            }
                        }
                        found.insert(binding);
                    }
                    if renew.is_some() && !found.is_empty() {
                        tx.prepare_cached(
                            "UPDATE response_affinities SET expires=?6
                         WHERE owner=?1 AND group_id=?2 AND model=?3
                         AND fingerprint IN (SELECT value FROM json_each(?4)) AND expires>?5",
                        )
                        .map_err(sql)?
                        .execute(params![
                            owner,
                            group,
                            model,
                            digests,
                            now,
                            now + RETENTION_MS
                        ])
                        .map_err(sql)?;
                    }
                }
            }
            Ok(found)
        })
    }
    pub fn remember(
        &self,
        access: &ClientAccess,
        keys: &[String],
        binding: &Binding,
        replay: Option<&Replay>,
    ) -> Result<()> {
        let owner = access.key_id.to_string();
        let group = access.group_id.to_string();
        let account = binding.account.to_string();
        let serialized = serde_json::to_string(binding)?;
        let digests = serde_json::to_string(keys)?;
        // Validate the original scopes as well as the dispatched scope. Cross-
        // group fallback must not leave a second, conflicting history behind.
        let (authorized, checks) = match replay {
            Some(plan) => (
                &plan.access,
                Some(serde_json::to_string(&Store::output_checks(keys, replay))?),
            ),
            None => (access, None),
        };
        let prior = replay
            .and_then(Replay::rebind)
            .map(|r| -> Result<_> {
                Ok((
                    serde_json::to_string(&r.original)?,
                    serde_json::to_string(&r.keys)?,
                ))
            })
            .transpose()?;
        self.ops.with_response_access(authorized, &binding.model, |tx| {
            let now = crate::now_ms() as i64;
            if let Some(checks) = checks {
                let mut read = tx.prepare_cached(LOOKUP).map_err(sql)?;
                for scope in authorized.scopes().filter(|s| s.allows_here(&binding.model)) {
                    let mut rows = read.query(params![owner,scope.group_id.to_string(),binding.model,checks,now]).map_err(sql)?;
                    while let Some(row) = rows.next().map_err(sql)? {
                        if row.get::<_, String>(0).map_err(sql)? != serialized { return Err(mismatch()); }
                    }
                }
            }
            if let Some((original, inputs)) = prior && original != serialized {
                for scope in authorized.scopes().filter(|s| s.allows_here(&binding.model)) {
                    let source = scope.group_id.to_string();
                    let mut read = tx.prepare_cached(LOOKUP).map_err(sql)?;
                    let mut rows = read.query(params![owner,source,binding.model,inputs,now]).map_err(sql)?;
                    while let Some(row) = rows.next().map_err(sql)? {
                        let found: String = row.get(0).map_err(sql)?;
                        if found != original && found != serialized { return Err(mismatch()); }
                    }
                    // References must still resolve to the old route. Never grant
                    // ownership of a client-supplied item ID to a new account.
                    tx.execute("INSERT OR IGNORE INTO response_affinities(owner,group_id,model,fingerprint,account,binding,expires)
                        SELECT owner,group_id,model,'ref:'||substr(fingerprint,4),account,binding,expires
                        FROM response_affinities WHERE owner=?1 AND group_id=?2 AND model=?3
                        AND fingerprint IN (SELECT value FROM json_each(?4)) AND fingerprint GLOB 'id:*'
                        AND expires>?5 AND binding=?6", params![owner,source,binding.model,inputs,now,original]).map_err(sql)?;
                    tx.execute("DELETE FROM response_affinities WHERE owner=?1 AND group_id=?2 AND model=?3
                        AND fingerprint IN (SELECT value FROM json_each(?4)) AND expires>?5 AND binding=?6",
                        params![owner,source,binding.model,inputs,now,original]).map_err(sql)?;
                }
            }
            if !keys.is_empty() {
                // A skipped upsert means a still-live encrypted digest belongs
                // to a different route. Roll back the entire batch, including
                // new fingerprints and the usage triggers. Item IDs retain
                // their original overwrite semantics.
                let changed = tx.prepare_cached(
                    "INSERT INTO response_affinities(owner,group_id,model,fingerprint,account,binding,expires)
                     SELECT ?1,?2,?3,value,?5,?6,?7 FROM json_each(?4) WHERE true
                     ON CONFLICT(owner,group_id,model,fingerprint) DO UPDATE SET
                        binding=excluded.binding,account=excluded.account,expires=excluded.expires
                     WHERE response_affinities.expires<=?8 OR response_affinities.binding=excluded.binding
                        OR excluded.fingerprint NOT GLOB 'encrypted:*'"
                ).map_err(sql)?.execute(params![owner,group,binding.model,digests,account,serialized,now+RETENTION_MS,now]).map_err(sql)?;
                if changed != keys.len() { return Err(mismatch()); }
            }
            if Operations::binding_budget_exceeded(tx,self.budget as i64,now).map_err(sql)? {
                return Err(Error::new("RESPONSE_STORAGE_FULL",
                    &format!("账户绑定超过逻辑预算 {} 字节；请调整 BRIDGE_RESPONSE_BINDING_BYTES。",self.budget)));
            }
            Ok(())
        })
    }
    pub fn snapshot(&self) -> Result<Value> {
        let (count, bytes) = self.ops.binding_totals(crate::now_ms() as i64)?;
        Ok(
            json!({"count":count,"bytes":bytes,"maxBytes":self.budget,"ttlSeconds":RETENTION_MS/1000,"persistent":true,"bodiesStored":false}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::super::Store;
    use super::*;
    use crate::operations::{ApiKeyCreate, DEFAULT_GROUP};
    use uuid::Uuid;
    fn fixture(root: &std::path::Path) -> (Arc<Operations>, Store, ClientAccess, String, Binding) {
        let ops = Operations::open(root).unwrap();
        let key = ops
            .create_api_key(ApiKeyCreate {
                denied_models: vec![],
                fast_mode: false,
                name: "persistence test".into(),
                group_ids: vec![DEFAULT_GROUP],
                models: vec!["m".into()],
                expires_in_days: None,
                max_concurrency: 1,
            })
            .unwrap()
            .secret;
        let access = ops.authenticate_api_key(&key).unwrap();
        let store = Store::with_persistent_bindings(ops.clone()).unwrap();
        let binding = Binding {
            account: Uuid::new_v4(),
            model: "m".into(),
            provider: [3; 32],
        };
        (ops, store, access, key, binding)
    }
    fn response(id: &str) -> Value {
        json!({"id":id,"model":"m","store":false,"output":[{"type":"reasoning","id":format!("r_{id}"),"summary":[],"encrypted_content":format!("OPAQUE_{id}")}]})
    }
    #[test]
    fn unbound_history_is_remembered_after_acceptance_and_conflicts_roll_back() {
        let root = tempfile::tempdir().unwrap();
        let (ops, store, access, _, binding) = fixture(root.path());
        let history = vec![
            json!({"type":"compaction","encrypted_content":"IMPORTED_PRIVATE_COMPACTION"}),
            json!({"id":"client-message","role":"user","content":"IMPORTED_PRIVATE_PROMPT"}),
        ];
        assert_eq!(
            store.binding_for_history(&access, "m", &history).unwrap(),
            None
        );
        store.renew(&access, "m", &history, &binding).unwrap();
        assert_eq!(store.snapshot()["count"], 0);
        store
            .remember_exchange(&access, &history, &json!({"output":[]}), &binding)
            .unwrap();
        assert_eq!(
            store.binding_for_history(&access, "m", &history).unwrap(),
            Some(binding.clone())
        );
        assert_eq!(
            store
                .binding_for_history(&access, "m", &history[1..])
                .unwrap(),
            None
        );
        let other = Binding {
            account: Uuid::new_v4(),
            ..binding.clone()
        };
        let unknown = json!({"type":"compaction","encrypted_content":"STILL_UNBOUND"});
        let mixed = vec![unknown.clone(), history[0].clone()];
        assert_eq!(
            store
                .remember_exchange(&access, &mixed, &response("rejected"), &other)
                .unwrap_err()
                .code,
            "RESPONSE_CHAIN_MISMATCH"
        );
        assert_eq!(
            store.binding_for_history(&access, "m", &[unknown]).unwrap(),
            None
        );
        assert_eq!(store.snapshot()["count"], 1);
        ops.with_response_db(|db| {
            let serialized: String = db
                .query_row(
                    "SELECT group_concat(binding || fingerprint) FROM response_affinities",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(!serialized.contains("IMPORTED_PRIVATE"));
            Ok(())
        })
        .unwrap();
    }
    #[test]
    fn only_fingerprints_survive_restart_and_legacy_bodies_are_inaccessible() {
        let root = tempfile::tempdir().unwrap();
        let (ops, store, access, key, binding) = fixture(root.path());
        let private = json!({"id":"private","model":"m","output":[
            {"type":"message","id":"answer","role":"assistant","content":[{"type":"output_text","text":"NEVER_WRITE_REPLY"}]},
            {"type":"reasoning","id":"private-item","summary":[],"encrypted_content":"NEVER_WRITE_ENCRYPTED"}
        ]});
        assert!(
            store
                .save_bound(
                    &access,
                    vec![json!({"role":"user","content":"NEVER_WRITE_PROMPT"})],
                    &private,
                    Some(binding.clone()),
                    None
                )
                .is_err()
        );
        store.remember_binding(&access, &private, &binding).unwrap();
        ops.with_response_db(|db| {
            let tables: i64 = db.query_row("SELECT COUNT(*) FROM sqlite_master WHERE name IN ('response_records','response_refs')", [], |r| r.get(0)).unwrap();
            assert_eq!(tables, 0);
            let serialized: String = db.query_row("SELECT group_concat(binding || fingerprint) FROM response_affinities", [], |r| r.get(0)).unwrap();
            assert!(!serialized.contains("NEVER_WRITE"));
            // Existing data is left untouched, but cannot be read or resumed by ID.
            db.execute_batch("CREATE TABLE response_records(id TEXT, history TEXT); INSERT INTO response_records VALUES('legacy','OLD_BODY');").unwrap();
            Ok(())
        }).unwrap();
        assert_eq!(store.snapshot()["bodiesStored"], false);
        drop(store);
        drop(ops);
        let bytes = std::fs::read(root.path().join("operations.sqlite3")).unwrap();
        assert!(
            !bytes
                .windows(b"NEVER_WRITE".len())
                .any(|w| w == b"NEVER_WRITE")
        );
        let ops = Operations::open(root.path()).unwrap();
        let access = ops.authenticate_api_key(&key).unwrap();
        let store = Store::with_persistent_bindings(ops.clone()).unwrap();
        for id in ["private", "legacy"] {
            assert!(store.get(&access, id).is_err());
            assert!(store.continuation(&access, id).is_err());
            assert!(store.delete(&access, id).is_err());
        }
        assert_eq!(
            store
                .binding_for_history(&access, "m", private["output"].as_array().unwrap())
                .unwrap(),
            Some(binding)
        );
        ops.with_response_db(|db| {
            assert_eq!(
                db.query_row(
                    "SELECT history FROM response_records WHERE id='legacy'",
                    [],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
                "OLD_BODY"
            );
            Ok(())
        })
        .unwrap();
    }
    #[test]
    fn only_authorized_continuations_renew_and_expired_history_is_unbound() {
        let root = tempfile::tempdir().unwrap();
        let (ops, store, access, _, binding) = fixture(root.path());
        let saved = response("first");
        store.remember_binding(&access, &saved, &binding).unwrap();
        let expiry = crate::now_ms() as i64 + 60_000;
        ops.with_response_db(|db| {
            db.execute("UPDATE response_affinities SET expires=?1", [expiry])
                .unwrap();
            Ok(())
        })
        .unwrap();
        let history = saved["output"].as_array().unwrap();
        store.binding_for_history(&access, "m", history).unwrap();
        let wrong = Binding {
            account: Uuid::new_v4(),
            ..binding.clone()
        };
        assert!(store.renew(&access, "m", history, &wrong).is_err());
        let read_expiry = || {
            ops.with_response_db(|db| {
                Ok(db
                    .query_row("SELECT MIN(expires) FROM response_affinities WHERE fingerprint LIKE 'encrypted:%'", [], |r| {
                        r.get::<_, i64>(0)
                    })
                    .unwrap())
            })
            .unwrap()
        };
        assert_eq!(read_expiry(), expiry);
        assert!(
            store
                .binding_for_history(&access, "other-model", history)
                .is_err()
        );
        store.renew(&access, "m", history, &binding).unwrap();
        assert!(read_expiry() > crate::now_ms() as i64 + 29 * 86_400_000);
        ops.with_response_db(|db| {
            db.execute("UPDATE response_affinities SET expires=0", [])
                .unwrap();
            Ok(())
        })
        .unwrap();
        assert_eq!(
            store.binding_for_history(&access, "m", history).unwrap(),
            None
        );
    }
    #[tokio::test]
    async fn short_publications_bypass_waiting_history_writers_and_cancel_releases_the_slot() {
        let root = tempfile::tempdir().unwrap();
        let (_ops, store, ..) = fixture(root.path());
        let writer = store.publication_slot(1024).await.unwrap();
        {
            let queued = store.publication_slot(512);
            tokio::pin!(queued);
            assert!(futures_util::poll!(&mut queued).is_pending());
            assert!(matches!(
                futures_util::poll!(std::pin::pin!(store.publication_slot(1))),
                std::task::Poll::Ready(None)
            ));
        }
        drop(writer);
        assert!(matches!(
            futures_util::poll!(std::pin::pin!(store.publication_slot(512))),
            std::task::Poll::Ready(Some(_))
        ));
    }

    #[test]
    fn batched_history_rolls_back_conflicts_and_rebinds_only_expired_digests() {
        let dir = tempfile::tempdir().unwrap();
        let (ops, store, access, _, binding) = fixture(dir.path());
        let history: Vec<_> = (0..1024)
            .map(|i| json!({"type":"reasoning","encrypted_content":format!("opaque-{i}")}))
            .collect();
        let remember = |items: &[Value], who: &Binding| {
            store.remember_exchange(&access, items, &json!({"output":[]}), who)
        };
        remember(&history, &binding).unwrap();
        let other = Binding {
            account: Uuid::new_v4(),
            ..binding.clone()
        };
        let mut mixed = vec![json!({"type":"reasoning","encrypted_content":"new"})];
        mixed.push(history[1].clone());
        assert_eq!(
            remember(&mixed, &other).unwrap_err().code,
            "RESPONSE_CHAIN_MISMATCH"
        );
        assert_eq!(store.snapshot()["count"], 1024);
        assert_eq!(
            store
                .binding_for_history(&access, "m", &mixed[..1])
                .unwrap(),
            None
        );
        remember(&mixed[..1], &other).unwrap();
        assert_eq!(
            store
                .binding_for_history(&access, "m", &mixed)
                .unwrap_err()
                .code,
            "RESPONSE_CHAIN_MISMATCH"
        );
        assert_eq!(
            store
                .renew(&access, "m", &mixed, &binding)
                .unwrap_err()
                .code,
            "RESPONSE_CHAIN_MISMATCH"
        );
        ops.with_response_db(|db| {
            db.execute("UPDATE response_affinities SET expires=0", [])
                .unwrap();
            Ok(())
        })
        .unwrap();
        mixed.push(mixed[0].clone());
        remember(&mixed, &other).unwrap();
        assert_eq!(
            store.binding_for_history(&access, "m", &mixed).unwrap(),
            Some(other)
        );
        assert_eq!(store.snapshot()["count"], 2);
    }

    #[test]
    fn key_deletion_clears_fingerprints() {
        let root = tempfile::tempdir().unwrap();
        let (ops, store, access, _, binding) = fixture(root.path());
        let saved = response("parent");
        store.remember_binding(&access, &saved, &binding).unwrap();
        let revision = ops.list_api_keys().unwrap()[0].revision;
        ops.delete_api_key(access.key_id, revision).unwrap();
        assert!(
            store
                .binding_for_history(&access, "m", saved["output"].as_array().unwrap())
                .is_err()
        );
        ops.with_response_db(|db| {
            assert_eq!(
                db.query_row("SELECT COUNT(*) FROM response_affinities", [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
            Ok(())
        })
        .unwrap();
    }
    #[test]
    fn revocation_and_account_deletion_clear_persisted_state_without_cross_key_access() {
        let root = tempfile::tempdir().unwrap();
        let (ops, store, access, _, binding) = fixture(root.path());
        ops.register_accounts(&[(binding.account, "persistent account".into())])
            .unwrap();
        let other = ops
            .create_api_key(ApiKeyCreate {
                denied_models: vec![],
                fast_mode: false,
                name: "other".into(),
                group_ids: vec![DEFAULT_GROUP],
                models: vec!["m".into()],
                expires_in_days: None,
                max_concurrency: 1,
            })
            .unwrap();
        let other = ops.authenticate_api_key(&other.secret).unwrap();
        let saved = response("private-chain");
        for caller in [&access, &other] {
            store.remember_binding(caller, &saved, &binding).unwrap();
        }
        let unique = response("owner-only");
        store.remember_binding(&access, &unique, &binding).unwrap();
        assert!(store.get(&other, "owner-only").is_err());
        assert_eq!(
            store
                .binding_for_history(&other, "m", unique["output"].as_array().unwrap())
                .unwrap(),
            None
        );
        let revision = ops
            .list_api_keys()
            .unwrap()
            .into_iter()
            .find(|k| k.id == access.key_id)
            .unwrap()
            .revision;
        ops.update_api_key(
            access.key_id,
            crate::operations::ApiKeyUpdate {
                revision,
                state: Some("revoked".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            store
                .binding_for_history(&access, "m", saved["output"].as_array().unwrap())
                .is_err()
        );
        assert!(
            store
                .binding_for_history(&other, "m", saved["output"].as_array().unwrap())
                .is_ok()
        );
        ops.begin_account_delete(
            binding.account,
            ops.snapshot()["revision"].as_u64().unwrap(),
        )
        .unwrap();
        ops.finish_account_delete(binding.account).unwrap();
        assert_eq!(
            store
                .binding_for_history(&other, "m", saved["output"].as_array().unwrap())
                .unwrap(),
            None
        );
        ops.with_response_db(|db| {
            let count: i64 = db
                .query_row("SELECT COUNT(*) FROM response_affinities", [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 0);
            Ok(())
        })
        .unwrap();
    }
    #[test]
    fn budget_exhaustion_skips_new_bindings_and_cache_eviction_preserves_lane_heads() {
        let root = tempfile::tempdir().unwrap();
        let (ops, _, access, _, binding) = fixture(root.path());
        let store = Store {
            disk: Some(Disk {
                ops: ops.clone(),
                budget: 1,
            }),
            ..Store::default()
        };
        store
            .remember_binding(&access, &response("big"), &binding)
            .unwrap();
        ops.with_response_db(|db| {
            assert_eq!(
                db.query_row("SELECT COUNT(*) FROM response_affinities", [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
            Ok(())
        })
        .unwrap();
        let cache = Store::default();
        cache
            .save(
                &access,
                vec![],
                &json!({"id":"head","model":"m","output":[]}),
            )
            .unwrap();
        cache.pin_latest(Some("slow-lane"), "head");
        for i in 0..140 {
            cache
                .save(
                    &access,
                    vec![],
                    &json!({"id":format!("r{i}"),"model":"m","output":[]}),
                )
                .unwrap();
        }
        assert!(cache.get(&access, "head").is_ok());
        assert!(cache.get(&access, "r139").is_ok());
        assert!(cache.get(&access, "r0").is_err());
    }
}

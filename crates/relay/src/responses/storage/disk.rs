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

pub(super) struct Disk {
    pub ops: Arc<Operations>,
    pub budget: usize,
    pub lookups: std::sync::Mutex<Lookups>,
}
fn sql(_: rusqlite::Error) -> Error {
    Error::new("RESPONSE_STORAGE", "账户绑定数据库读写失败。")
}

// The model is fixed by the scope. Only the shared route supplies the account and provider.
fn read_binding(row: &rusqlite::Row<'_>, model: &str) -> Result<Binding> {
    Ok(Binding {
        account: row
            .get::<_, String>(0)
            .map_err(sql)?
            .parse()
            .map_err(|_| mismatch())?,
        model: model.to_owned(),
        provider: row.get(1).map_err(sql)?,
    })
}

// A one-byte namespace followed by the complete digest. Encode the batch once
// outside the lock. json_each supplies both the digest and its input position.
fn packed(keys: &[String]) -> Result<String> {
    let mut json = String::with_capacity(keys.len() * 69 + 2);
    json.push('[');
    for (index, key) in keys.iter().enumerate() {
        let (kind, digest) = key.split_once(':').ok_or_else(mismatch)?;
        if digest.len() != 64 || !digest.as_bytes().iter().all(u8::is_ascii_hexdigit) {
            return Err(mismatch());
        }
        if index != 0 {
            json.push(',');
        }
        json.push('"');
        json.push_str(match kind {
            "id" => "01",
            "encrypted" => "02",
            "ref" => "03",
            _ => return Err(mismatch()),
        });
        json.push_str(digest);
        json.push('"');
    }
    json.push(']');
    Ok(json)
}

macro_rules! lookup {
    ($fields:literal) => {
        concat!(
            "SELECT ",
            $fields,
            "
        FROM response_scopes s CROSS JOIN json_each(?4) k
        CROSS JOIN response_history h CROSS JOIN response_routes r
        WHERE s.owner=?1 AND s.group_id=?2 AND s.model=?3 AND h.scope=s.id
        AND h.fingerprint=unhex(k.value) AND h.expires>?5 AND r.id=h.route"
        )
    };
}
const LOOKUP: &str = lookup!("DISTINCT r.account,r.provider");
const INDEXED: &str = lookup!("r.account,r.provider,k.key,h.route");
const RENEW: &str = lookup!("DISTINCT r.account,r.provider,(h.expires<=?6 OR h.expires>?7)");

#[derive(Default, Clone, Copy, serde::Serialize)]
struct Hits {
    checked: u64,
    matched: u64,
}
#[derive(Default, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Lookups {
    encrypted: Hits,
    item_id: Hits,
    reference: Hits,
}
impl Lookups {
    pub(super) fn count(&mut self, keys: &[String], hits: &[bool]) {
        for (key, &hit) in keys.iter().zip(hits) {
            let count = match key.split_once(':') {
                Some(("encrypted", _)) => &mut self.encrypted,
                Some(("id", _)) => &mut self.item_id,
                Some(("ref", _)) => &mut self.reference,
                _ => continue,
            };
            count.checked += 1;
            count.matched += u64::from(hit);
        }
    }
}

pub(super) enum Read<'a> {
    Owners,
    Trace(&'a mut [bool]),
    Index(&'a mut HashMap<String, Binding>),
    Renew(&'a Binding),
}

pub(super) fn lookup_event(keys: &[String], hits: &[bool]) -> Value {
    let mut counts = Lookups::default();
    counts.count(keys, hits);
    let mut event = json!(counts);
    event["event"] = json!("response_binding_lookup");
    event
}

impl Disk {
    pub fn bindings(
        &self,
        access: &ClientAccess,
        model: &str,
        keys: &[String],
        mut mode: Read<'_>,
    ) -> Result<HashSet<Binding>> {
        // Only immutable request data is processed outside the admission lock.
        // Authorization, expiry, conflict checks and renewal share one transaction.
        let digests = packed(keys)?;
        let owner = access.key_id.to_string();
        let mut renewed = 0;
        let query = match mode {
            Read::Owners => LOOKUP,
            Read::Index(_) | Read::Trace(_) => INDEXED,
            Read::Renew(_) => RENEW,
        };
        let found = self.ops.with_response_access(access, model, |tx| {
            let now = crate::now_ms() as i64;
            let expires = now + Operations::RESPONSE_BINDING_TTL_MS;
            let cutoff = expires - Operations::BINDING_RENEW_INTERVAL_MS;
            let mut found = HashSet::new();
            if !keys.is_empty() {
                let mut read = tx.prepare_cached(query).map_err(sql)?;
                let mut last_traced = None;
                for scope in access.scopes().filter(|s| s.allows_here(model)) {
                    let group = scope.group_id.to_string();
                    let mut due = false;
                    let mut rows = if matches!(mode, Read::Renew(_)) {
                        read.query(params![owner, group, model, digests, now, cutoff, expires])
                    } else {
                        read.query(params![owner, group, model, digests, now])
                    }
                    .map_err(sql)?;
                    while let Some(row) = rows.next().map_err(sql)? {
                        if let Read::Trace(hits) = &mut mode {
                            // json_each over a serialized Vec yields zero-based integer indices.
                            hits[row.get::<_, i64>(2).map_err(sql)? as usize] = true;
                            let route:i64=row.get(3).map_err(sql)?;
                            if last_traced.replace(route)==Some(route) {
                                continue;
                            }
                        }
                        let binding = read_binding(row, model)?;
                        match &mut mode {
                            Read::Renew(expected) => {
                                if *expected != &binding {
                                    return Err(mismatch());
                                }
                                due |= row.get::<_, bool>(2).map_err(sql)?;
                            }
                            Read::Index(owners) => {
                                let key = keys[row.get::<_,i64>(2).map_err(sql)? as usize].clone();
                                if owners
                                    .insert(key, binding.clone())
                                    .is_some_and(|old| old != binding)
                                {
                                    return Err(mismatch());
                                }
                            }
                            Read::Trace(_) | Read::Owners => {}
                        }
                        found.insert(binding);
                    }
                    if due {
                        renewed += tx
                            .prepare_cached(
                                "UPDATE response_history SET expires=?6
                         WHERE scope=(SELECT id FROM response_scopes WHERE owner=?1 AND group_id=?2 AND model=?3)
                         AND fingerprint IN (SELECT unhex(value) FROM json_each(?4)) AND expires>?5
                         AND (expires<=?7 OR expires>?6)",
                            )
                            .map_err(sql)?
                            .execute(params![owner, group, model, digests, now, expires, cutoff])
                            .map_err(sql)?;
                    }
                }
            }
            Ok(found)
        })?;
        if matches!(mode, Read::Renew(_)) && !keys.is_empty() && crate::service_log::debug_enabled()
        {
            crate::service_log::debug(format_args!(
                "{}",
                json!({"event":"response_binding_renew","checked":keys.len(),"updated":renewed})
            ));
        }
        Ok(found)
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
        let digests = packed(keys)?;
        // Validate the original scopes as well as the dispatched scope. Cross-
        // group fallback must not leave a second, conflicting history behind.
        let (authorized, checks) = match replay {
            Some(plan) => (
                &plan.access,
                Some(packed(&Store::output_checks(keys, replay))?),
            ),
            None => (access, None),
        };
        let prior = replay
            .and_then(Replay::rebind)
            .map(|r| packed(&r.keys).map(|keys| (&r.original, keys)))
            .transpose()?;
        let changed = self.ops.with_response_access(authorized, &binding.model, |tx| {
            let now = crate::now_ms() as i64;
            if let Some(checks) = checks {
                let mut read = tx.prepare_cached(LOOKUP).map_err(sql)?;
                for scope in authorized.scopes().filter(|s| s.allows_here(&binding.model)) {
                    let mut rows = read.query(params![owner,scope.group_id.to_string(),binding.model,checks,now]).map_err(sql)?;
                    while let Some(row) = rows.next().map_err(sql)? {
                        if &read_binding(row, &binding.model)? != binding { return Err(mismatch()); }
                    }
                }
            }
            if let Some((original, inputs)) = prior && original != binding {
                let original_account = original.account.to_string();
                for scope in authorized.scopes().filter(|s| s.allows_here(&binding.model)) {
                    let source = scope.group_id.to_string();
                    let mut read = tx.prepare_cached(LOOKUP).map_err(sql)?;
                    let mut rows = read.query(params![owner,source,binding.model,inputs,now]).map_err(sql)?;
                    while let Some(row) = rows.next().map_err(sql)? {
                        let found = read_binding(row, &binding.model)?;
                        if &found != original && &found != binding { return Err(mismatch()); }
                    }
                    // Keep the old route for explicit references even if this ID is retired.
                    let args = params![owner,source,binding.model,inputs,now,original_account,original.provider];
                    tx.prepare_cached("INSERT INTO response_history(scope,fingerprint,route,expires)
                        SELECT scope,CAST(x'03'||substr(fingerprint,2) AS BLOB),route,expires
                        FROM response_history WHERE scope=(SELECT id FROM response_scopes
                            WHERE owner=?1 AND group_id=?2 AND model=?3)
                        AND fingerprint IN (SELECT unhex(value) FROM json_each(?4) WHERE substr(value,1,2)='01')
                        AND expires>?5 AND route=(SELECT id FROM response_routes WHERE account=?6 AND provider=?7)
                        ON CONFLICT(scope,fingerprint) DO NOTHING").map_err(sql)?.execute(args).map_err(sql)?;
                    tx.prepare_cached("DELETE FROM response_history WHERE scope=(SELECT id FROM response_scopes
                            WHERE owner=?1 AND group_id=?2 AND model=?3)
                        AND fingerprint IN (SELECT unhex(value) FROM json_each(?4)) AND expires>?5
                        AND route=(SELECT id FROM response_routes WHERE account=?6 AND provider=?7)")
                        .map_err(sql)?.execute(args).map_err(sql)?;
                }
            }
            let mut changed = 0;
            if !keys.is_empty() {
                let (scope,route) = Operations::history_ids(tx,&owner,&group,&binding.model,&account,&binding.provider).map_err(sql)?;
                let expires = now + Operations::RESPONSE_BINDING_TTL_MS;
                let cutoff = expires - Operations::BINDING_RENEW_INTERVAL_MS;
                changed = tx.prepare_cached(
                    "INSERT INTO response_history(scope,fingerprint,route,expires)
                     SELECT ?1,unhex(value),?2,?3 FROM json_each(?4) WHERE true
                     ON CONFLICT(scope,fingerprint) DO UPDATE SET route=excluded.route,expires=excluded.expires
                     WHERE (response_history.expires<=?5 OR response_history.route=excluded.route
                        OR substr(excluded.fingerprint,1,1)!=x'02')
                       AND (response_history.route!=excluded.route OR response_history.expires<=?6
                        OR response_history.expires>excluded.expires)"
                ).map_err(sql)?.execute(params![scope,route,expires,digests,now,cutoff]).map_err(sql)?;
                if changed != keys.len() && tx.prepare_cached(
                    "SELECT 1 FROM json_each(?1) k LEFT JOIN response_history h
                     ON h.scope=?2 AND h.fingerprint=unhex(k.value)
                     WHERE h.route IS NULL OR h.route!=?3 LIMIT 1"
                ).map_err(sql)?.exists(params![digests,scope,route]).map_err(sql)? {
                    return Err(mismatch());
                }
            }
            if Operations::binding_budget_exceeded(tx,self.budget as i64,now).map_err(sql)? {
                return Err(Error::new("RESPONSE_STORAGE_FULL",
                    &format!("账户绑定超过逻辑预算 {} 字节；请调整 BRIDGE_RESPONSE_BINDING_BYTES。",self.budget)));
            }
            Ok(changed)
        })?;
        if !keys.is_empty() && crate::service_log::debug_enabled() {
            crate::service_log::debug(format_args!(
                "{}",
                json!({"event":"response_binding_publish","written":changed,"skipped":keys.len()-changed})
            ));
        }
        Ok(())
    }
    pub fn snapshot(&self) -> Result<Value> {
        let (direct, bytes, history) = self.ops.binding_totals(crate::now_ms() as i64)?;
        Ok(
            json!({"count":direct+history,"historyCount":history,"sessionCount":self.ops.session_binding_count(),"lookups":*self.lookups.lock().unwrap(),"bytes":bytes,"maxBytes":self.budget,"ttlSeconds":Operations::RESPONSE_BINDING_TTL_MS/1000,"persistent":true,"bodiesStored":false}),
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
    fn same_account_cannot_replace_a_live_ciphertext_from_another_provider() {
        let root = tempfile::tempdir().unwrap();
        let (_, store, access, _, binding) = fixture(root.path());
        let saved = response("original");
        store.remember_binding(&access, &saved, &binding).unwrap();
        let replacement = Binding {
            provider: [0; 32],
            ..binding.clone()
        };
        assert_eq!(
            store
                .remember_binding(&access, &saved, &replacement)
                .unwrap_err()
                .code,
            "RESPONSE_CHAIN_MISMATCH"
        );
        assert_eq!(
            store
                .binding_for_history(&access, "m", saved["output"].as_array().unwrap())
                .unwrap(),
            Some(binding)
        );
        assert_eq!(store.snapshot()["bytes"], 2 * 57 + 81 + 76);
    }

    #[test]
    fn debug_lookup_counts_distinct_hits_without_reporting_private_values() {
        let root = tempfile::tempdir().unwrap();
        let (_, store, access, _, binding) = fixture(root.path());
        store
            .remember_binding(&access, &response("private"), &binding)
            .unwrap();
        let history = vec![
            json!({"type":"item_reference","id":"r_private"}),
            json!({"type":"reasoning","encrypted_content":"OPAQUE_private"}),
            json!({"type":"reasoning","encrypted_content":"OPAQUE_private"}),
            json!({"type":"reasoning","encrypted_content":"unbound"}),
        ];
        let keys = Store::routing_keys(&history);
        assert_eq!(keys.len(), 4);
        let disk = store.disk.as_ref().unwrap();
        let owners = disk.bindings(&access, "m", &keys, Read::Owners).unwrap();
        store.bindings_for_keys(&access, "m", &keys, true).unwrap();
        store.bindings_for_keys(&access, "m", &keys, false).unwrap();
        assert_eq!(
            store.snapshot()["lookups"],
            json!({"encrypted":{"checked":2,"matched":1},
          "itemId":{"checked":1,"matched":1},"reference":{"checked":1,"matched":0}})
        );
        let mut hits = vec![false; keys.len()];
        assert_eq!(
            disk.bindings(&access, "m", &keys, Read::Trace(&mut hits))
                .unwrap(),
            owners
        );
        assert_eq!(owners, HashSet::from([binding]));
        assert_eq!(
            lookup_event(&keys, &hits),
            json!({
                "event":"response_binding_lookup", "encrypted":{"checked":2,"matched":1},
                "itemId":{"checked":1,"matched":1},"reference":{"checked":1,"matched":0}
            })
        );
    }

    #[test]
    fn only_due_fingerprints_renew_and_new_outputs_still_bind() {
        let dir = tempfile::tempdir().unwrap();
        let (ops, store, access, _, binding) = fixture(dir.path());
        let history: Vec<_> = (0..4)
            .map(|n| json!({"type":"reasoning","encrypted_content":n.to_string()}))
            .collect();
        let keys = Store::routing_keys(&history);
        store
            .remember_exchange(&access, &history, &json!({"output":[]}), &binding)
            .unwrap();
        let now = crate::now_ms() as i64;
        let expiry = now + Operations::RESPONSE_BINDING_TTL_MS;
        let recent = expiry - 60_000;
        ops.with_response_db(|db| {
            for (key, end) in keys
                .iter()
                .zip([recent, expiry - 3_600_000, expiry + 86_400_000, 0])
            {
                db.execute(
                    "UPDATE response_history SET expires=?2 WHERE fingerprint=unhex('02'||substr(?1,11))",
                    params![key, end],
                )
                .unwrap();
            }
            Ok(())
        })
        .unwrap();
        store.renew(&access, "m", &keys, &binding).unwrap();
        ops.with_response_db(|db| {
            let end = |n: usize| {
                db.query_row(
                    "SELECT expires FROM response_history WHERE fingerprint=unhex('02'||substr(?1,11))",
                    [&keys[n]],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap()
            };
            assert_eq!(end(0), recent);
            assert!(
                (expiry..=crate::now_ms() as i64 + Operations::RESPONSE_BINDING_TTL_MS)
                    .contains(&end(1))
            );
            assert_eq!(end(1), end(2));
            assert_eq!(end(3), 0);
            Ok(())
        })
        .unwrap();
        assert_eq!(store.snapshot()["count"], 3);
        store
            .remember_exchange(&access, &history, &response("new"), &binding)
            .unwrap();
        assert_eq!(store.snapshot()["count"], 6);
        let changed = || ops.with_response_db(|db| Ok(db.total_changes())).unwrap();
        let before = changed();
        store
            .remember_exchange(&access, &history, &response("new"), &binding)
            .unwrap();
        assert_eq!(changed(), before);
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
        store
            .renew(&access, "m", &Store::routing_keys(&history), &binding)
            .unwrap();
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
                    "SELECT group_concat(hex(r.provider) || hex(h.fingerprint)) FROM response_history h JOIN response_routes r ON h.route=r.id",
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
            let serialized: String = db.query_row("SELECT group_concat(hex(r.provider) || hex(h.fingerprint)) FROM response_history h JOIN response_routes r ON h.route=r.id", [], |r| r.get(0)).unwrap();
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
        let ttl = 15 * 86_400_000_i64;
        let started = crate::now_ms() as i64;
        store.remember_binding(&access, &saved, &binding).unwrap();
        assert_eq!(store.snapshot()["ttlSeconds"], ttl / 1000);
        let read_expiry = || {
            ops.with_response_db(|db| {
                Ok(db
                    .query_row("SELECT MIN(expires) FROM response_history WHERE substr(fingerprint,1,1)=x'02'", [], |r| {
                        r.get::<_, i64>(0)
                    })
                    .unwrap())
            })
            .unwrap()
        };
        assert!((started + ttl..=crate::now_ms() as i64 + ttl).contains(&read_expiry()));
        let expiry = crate::now_ms() as i64 + 60_000;
        ops.with_response_db(|db| {
            db.execute("UPDATE response_history SET expires=?1", [expiry])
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
        assert!(
            store
                .renew(&access, "m", &Store::routing_keys(history), &wrong)
                .is_err()
        );
        assert_eq!(read_expiry(), expiry);
        assert!(
            store
                .binding_for_history(&access, "other-model", history)
                .is_err()
        );
        let renewed = crate::now_ms() as i64;
        store
            .renew(&access, "m", &Store::routing_keys(history), &binding)
            .unwrap();
        assert!((renewed + ttl..=crate::now_ms() as i64 + ttl).contains(&read_expiry()));
        ops.with_response_db(|db| {
            db.execute("UPDATE response_history SET expires=0", [])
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
        let changes = || ops.with_response_db(|db| Ok(db.total_changes())).unwrap();
        let before = changes();
        store
            .renew(&access, "m", &Store::routing_keys(&history), &binding)
            .unwrap();
        remember(&history, &binding).unwrap();
        assert_eq!(
            changes(),
            before,
            "replaying 1024 fresh digests must not rewrite any row"
        );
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
                .renew(&access, "m", &Store::routing_keys(&mixed), &binding)
                .unwrap_err()
                .code,
            "RESPONSE_CHAIN_MISMATCH"
        );
        ops.with_response_db(|db| {
            db.execute("UPDATE response_history SET expires=0", [])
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
                db.query_row("SELECT COUNT(*) FROM response_history", [], |r| r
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
                .query_row("SELECT COUNT(*) FROM response_history", [], |r| r.get(0))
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
                lookups: Default::default(),
            }),
            ..Store::default()
        };
        store
            .remember_binding(&access, &response("big"), &binding)
            .unwrap();
        ops.with_response_db(|db| {
            assert_eq!(
                db.query_row("SELECT COUNT(*) FROM response_history", [], |r| r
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

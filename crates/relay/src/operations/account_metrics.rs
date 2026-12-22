//! Account-page aggregation: all inference rows, independent of history paging.
use super::{Operations, storage};
use crate::error::{Error, Result};
use rusqlite::params;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccountMetricsQuery {
    pub from: i64,
    pub to: i64,
    pub account_id: Option<Uuid>,
}

fn aggregate(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let succeeded: i64 = row.get(2)?;
    let failed: i64 = row.get(3)?;
    Ok(
        json!({"id":row.get::<_,Option<String>>(0)?,"requestCount":row.get::<_,i64>(1)?,
        "succeeded":succeeded,"failed":failed,
        "successRate":if succeeded+failed>0 {Some(succeeded as f64/(succeeded+failed) as f64)}else{None},
        "inputTokens":row.get::<_,Option<i64>>(4)?,"outputTokens":row.get::<_,Option<i64>>(5)?,
        "cachedInputTokens":row.get::<_,Option<i64>>(6)?,"totalTokens":row.get::<_,Option<i64>>(7)?,
        "usageKnownRequests":row.get::<_,i64>(8)?,
        "reasoningOutputTokens":row.get::<_,Option<i64>>(9)?,"reasoningKnownRequests":row.get::<_,i64>(10)?}),
    )
}

impl Operations {
    pub(crate) fn account_recently_used(&self, id: Uuid, since: u64) -> Result<bool> {
        let db = self.quota_db.lock().unwrap();
        // Maintenance must not keep an idle account active. Use completion time
        // so a long inference still counts as recent after it finishes.
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM retained_requests WHERE account_id=?1 AND kind='inference' AND CASE WHEN status IN ('running','queued') THEN 9223372036854775807 ELSE COALESCE(finished_at,started_at) END > ?2)",
            params![id.to_string(), since.min(i64::MAX as u64) as i64],
            |row| row.get(0),
        ).map_err(storage)
    }

    pub fn account_metrics(&self, query: AccountMetricsQuery) -> Result<Value> {
        if query.from < 0 || query.to < query.from || query.to.checked_sub(query.from).is_none() {
            return Err(Error::new("INVALID_INPUT", "统计日期范围无效。"));
        }
        let reader = self.history_db.lock().unwrap();
        let now = crate::now_ms() as i64;
        // Account details refresh every 30s. Expire the rolling window even without writes.
        let key = serde_json::to_string(&(&query, query.account_id.map(|_| now / 30_000)))?;
        if let Some(mut result) = self.history_cache.lock().unwrap().get(&reader, &key)? {
            result["updatedAt"] = crate::now_ms().into();
            return Ok(result);
        }
        let db = reader.unchecked_transaction().map_err(storage)?;
        let account = query.account_id.map(|id| id.to_string());
        let fields = "COUNT(*),SUM(status='succeeded' AND COALESCE(model_outcome,'') NOT IN ('queued','in_progress')),SUM(status='failed'),SUM(input_tokens),SUM(output_tokens),SUM(cached_input_tokens),SUM(input_tokens+output_tokens),COUNT(input_tokens+output_tokens),SUM(reasoning_output_tokens),COUNT(reasoning_output_tokens)";
        let mut filter =
            "kind='inference' AND account_id IS NOT NULL AND started_at>=?1 AND started_at<=?2"
                .to_owned();
        let mut bind: Vec<&dyn rusqlite::ToSql> = vec![&query.from, &query.to];
        if let Some(id) = &account {
            filter.push_str(" AND account_id=?3");
            bind.push(id);
        }
        let mut stmt = db.prepare(&format!("SELECT account_id,{fields} FROM retained_requests WHERE {filter} GROUP BY account_id ORDER BY account_id")).map_err(storage)?;
        let rows = stmt
            .query_map(bind.as_slice(), aggregate)
            .map_err(storage)?;
        let mut accounts = rows
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(storage)?;
        // Last use belongs to retained history, not just today's range.
        let last_sql = if account.is_some() {
            "SELECT account_id,started_at FROM retained_requests WHERE kind='inference' AND account_id=?1 ORDER BY started_at DESC LIMIT 1"
        } else {
            // Walk distinct ids using the leading index column, then seek
            // each last timestamp. Do not scan the entire retained journal.
            "WITH RECURSIVE ids(id) AS (
               SELECT MIN(account_id) FROM retained_requests WHERE kind='inference' AND account_id IS NOT NULL
               UNION ALL SELECT (SELECT MIN(account_id) FROM retained_requests WHERE kind='inference'
                    AND account_id IS NOT NULL AND account_id>ids.id) FROM ids WHERE id IS NOT NULL
             )
             SELECT id,(SELECT MAX(started_at) FROM retained_requests WHERE account_id=ids.id AND kind='inference')
             FROM ids WHERE id IS NOT NULL ORDER BY id"
        };
        let mut last = db.prepare(last_sql).map_err(storage)?;
        let positions: std::collections::HashMap<_, _> = accounts
            .iter()
            .enumerate()
            .filter_map(|(i, row)| Some((row["id"].as_str()?.to_owned(), i)))
            .collect();
        let last_rows = last
            .query_map(rusqlite::params_from_iter(account.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })
            .map_err(storage)?;
        for row in last_rows {
            let (id, at) = row.map_err(storage)?;
            if let Some(&index) = positions.get(&id) {
                accounts[index]["lastUsedAt"] = at.into();
            } else {
                accounts.push(json!({"id":id,"requestCount":0,"succeeded":0,"failed":0,"successRate":null,"inputTokens":null,"outputTokens":null,"reasoningOutputTokens":null,"reasoningKnownRequests":0,"cachedInputTokens":null,"totalTokens":null,"usageKnownRequests":0,"lastUsedAt":at}));
            }
        }
        let models = if account.is_some() {
            let mut stmt = db.prepare(&format!("SELECT model,{fields} FROM retained_requests WHERE {filter} GROUP BY model ORDER BY SUM(input_tokens+output_tokens) DESC,model")).map_err(storage)?;
            stmt.query_map(bind.as_slice(), aggregate)
                .map_err(storage)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(storage)?
        } else {
            vec![]
        };
        let recent = if let Some(id) = account {
            db.query_row(
                "SELECT COUNT(*) FILTER (WHERE error_code='UPSTREAM_RATE_LIMITED'),
                        AVG(status='succeeded') FILTER (WHERE status IN ('succeeded','failed') AND COALESCE(model_outcome,'') NOT IN ('queued','in_progress')),
                        AVG(first_delta_ms)
                 FROM retained_requests WHERE kind='inference' AND account_id=?1 AND started_at>?2 AND started_at<=?3",
                params![id,now.saturating_sub(86_400_000),now], |row| Ok(json!({
                    "rateLimited":row.get::<_,i64>(0)?,
                    "successRate":row.get::<_,Option<f64>>(1)?,
                    "averageModelFirstResponseMs":row.get::<_,Option<f64>>(2)?,
                }))).map_err(storage)?
        } else {
            Value::Null
        };
        let result = json!({"from":query.from,"to":query.to,"updatedAt":now,"accounts":accounts,"models":models,"recent24h":recent});
        self.history_cache.lock().unwrap().put(key, &result);
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rolling_window_is_independent_of_day_scope_and_counts_only_upstream_limits() {
        let dir = tempfile::tempdir().unwrap();
        let ops = Operations::open(dir.path()).unwrap();
        let id = Uuid::new_v4();
        let now = crate::now_ms() as i64;
        for (status, error, delta, age) in [
            ("succeeded", None, Some(100), 1),
            ("failed", Some("UPSTREAM_RATE_LIMITED"), None, 2),
            ("rejected", Some("ACCOUNT_COOLDOWN"), None, 3),
            (
                "failed",
                Some("UPSTREAM_RATE_LIMITED"),
                Some(900),
                86_500_000,
            ),
        ] {
            ops.inner.lock().unwrap().db.execute("INSERT INTO requests(id,account_id,kind,action,started_at,status,error_code,first_delta_ms) VALUES(?1,?2,'inference','test',?3,?4,?5,?6)",params![Uuid::new_v4().to_string(),id.to_string(),now-age,status,error,delta]).unwrap();
        }
        let result = ops
            .account_metrics(AccountMetricsQuery {
                from: 0,
                to: 1,
                account_id: Some(id),
            })
            .unwrap();
        assert_eq!(result["accounts"][0]["requestCount"], 0);
        assert_eq!(
            result["recent24h"],
            json!({"rateLimited":1,"successRate":0.5,"averageModelFirstResponseMs":100.0})
        );
    }

    #[test]
    fn quota_activity_ignores_maintenance_and_uses_inference_completion() {
        let dir = tempfile::tempdir().unwrap();
        let ops = Operations::open(dir.path()).unwrap();
        let account = Uuid::new_v4();
        assert!(!ops.account_recently_used(account, 1000).unwrap());
        let insert = |id: &str, kind: &str, start: i64, finish: Option<i64>, status: &str| {
            ops.inner.lock().unwrap().db.execute(
                "INSERT INTO requests(id,account_id,kind,action,started_at,finished_at,status) VALUES(?1,?2,?3,'test',?4,?5,?6)",
                params![id, account.to_string(), kind, start, finish, status],
            ).unwrap();
        };
        insert("refresh", "management", 2000, Some(2001), "succeeded");
        insert("old", "inference", 100, Some(1000), "succeeded");
        assert!(!ops.account_recently_used(account, 1000).unwrap());
        insert("long", "inference", 200, Some(2000), "succeeded");
        assert!(ops.account_recently_used(account, 1000).unwrap());
        assert!(!ops.account_recently_used(Uuid::new_v4(), 1000).unwrap());
        assert!(!ops.account_recently_used(account, 2000).unwrap());
        insert("running", "inference", 300, None, "running");
        assert!(ops.account_recently_used(account, 2000).unwrap());
    }
}

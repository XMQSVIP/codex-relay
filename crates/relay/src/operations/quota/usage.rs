//! Token totals are local observations, independent of upstream quota percentages.
use super::QuotaWindow;
use rusqlite::Connection;
use serde_json::{Value, json};
use uuid::Uuid;

/// Capture window boundaries alongside the policy under Inner. Attach totals
/// from one read-only WAL snapshot only after releasing the scheduler.
#[derive(Default)]
pub(in crate::operations) struct UsageBatch(Vec<(Uuid, Vec<QuotaWindow>)>);

#[derive(Default)]
pub(in crate::operations) struct WindowCache {
    version: i64,
    at: u64,
    next_start: Option<u64>,
    values: std::collections::HashMap<(Uuid, u64, u64), Value>,
}

impl WindowCache {
    fn refresh(&mut self, db: &Connection, now: u64) -> rusqlite::Result<()> {
        let version = db.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0))?;
        if self.at == 0
            || self.version != version
            || self.at > now
            || self.next_start.is_some_and(|at| at <= now)
        {
            // An existing future row may enter a window without another write.
            self.next_start = db.query_row(
                "SELECT MIN(started_at) FROM retained_requests WHERE started_at>?1",
                [now as i64],
                |r| Ok(r.get::<_, Option<i64>>(0)?.map(|at| at as u64)),
            )?;
            self.values.clear();
            self.version = version;
        }
        self.at = now;
        Ok(())
    }
}

impl UsageBatch {
    pub(super) fn capture(&mut self, id: Uuid, windows: &[QuotaWindow]) {
        self.0.push((id, windows.to_vec()));
    }

    pub(in crate::operations) fn fill<'a>(
        self,
        ops: &super::Operations,
        views: impl Iterator<Item = &'a mut Value>,
    ) {
        if self.0.iter().all(|(_, windows)| windows.is_empty()) {
            return;
        }
        let db = ops.quota_db.lock().unwrap();
        let tx = db.unchecked_transaction().ok();
        let now = crate::now_ms();
        let mut cache = ops.usage_cache.lock().unwrap();
        let reusable = tx.as_ref().is_some_and(|tx| cache.refresh(tx, now).is_ok());
        for ((id, windows), view) in self.0.into_iter().zip(views) {
            for (window, item) in windows
                .iter()
                .zip(view["windows"].as_array_mut().into_iter().flatten())
            {
                item["usage"] = tx
                    .as_ref()
                    .and_then(|db| {
                        if !reusable || window.bucket != "codex" {
                            return usage(db, id, window, now);
                        }
                        let end = window.resets_at?;
                        if now >= end {
                            return None;
                        }
                        let key = (id, window.duration_mins?, end);
                        if let Some(value) = cache.values.get(&key) {
                            let mut value = value.clone();
                            value["to"] = now.into();
                            return Some(value);
                        }
                        let value = usage(db, id, window, now)?;
                        if cache.values.len() < 4096 {
                            cache.values.insert(key, value.clone());
                        }
                        Some(value)
                    })
                    .unwrap_or(Value::Null);
            }
        }
    }
}

fn usage(db: &Connection, account: Uuid, window: &QuotaWindow, now: u64) -> Option<Value> {
    // Unknown buckets cannot be reliably mapped to the account's inference requests.
    if window.bucket != "codex" {
        return None;
    }
    let end = window.resets_at?;
    let duration = window.duration_mins?.checked_mul(60_000)?;
    let start = end.checked_sub(duration)?;
    // Do not extrapolate an expired window: the next window may start on demand.
    if duration == 0 || start > now || end <= now || now > i64::MAX as u64 {
        return None;
    }
    db.query_row(
        "SELECT COUNT(*), COUNT(input_tokens + output_tokens), SUM(input_tokens + output_tokens)
         FROM retained_requests WHERE account_id=?1 AND kind='inference'
         AND status NOT IN ('queued','running') AND COALESCE(model_outcome,'') NOT IN ('queued','in_progress')
         AND action NOT IN ('images.generations','images.edits') AND started_at>=?2 AND started_at<=?3",
        rusqlite::params![account.to_string(), start as i64, now as i64],
        |row| {
            let count: i64 = row.get(0)?;
            let known: i64 = row.get(1)?;
            let total: Option<i64> = row.get(2)?;
            Ok(json!({"from":start,"to":now,"requestCount":count,"usageKnownRequests":known,
                "totalTokens":if count == 0 {Some(0)} else {total}}))
        },
    ).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operations::Operations;

    #[test]
    fn window_totals_use_period_boundaries_and_do_not_double_count_cache() {
        let dir = tempfile::tempdir().unwrap();
        let ops = Operations::open(dir.path()).unwrap();
        let account = Uuid::new_v4();
        let inner = ops.inner.lock().unwrap();
        for (id, at, kind, owner, input, output) in [
            (
                "before",
                59_999,
                "inference",
                account,
                Some(1000),
                Some(1000),
            ),
            (
                "boundary",
                60_000,
                "inference",
                account,
                Some(100),
                Some(20),
            ),
            ("inside", 90_000, "inference", account, Some(200), Some(30)),
            ("missing", 90_000, "inference", account, None, None),
            (
                "maintenance",
                90_000,
                "maintenance",
                account,
                Some(1000),
                Some(1000),
            ),
            (
                "other",
                90_000,
                "inference",
                Uuid::new_v4(),
                Some(1000),
                Some(1000),
            ),
            (
                "future",
                110_000,
                "inference",
                account,
                Some(1000),
                Some(1000),
            ),
        ] {
            inner.db.execute("INSERT INTO requests(id,account_id,kind,action,started_at,status,input_tokens,output_tokens,cached_input_tokens) VALUES(?1,?2,?3,'test',?4,'succeeded',?5,?6,50)",
                rusqlite::params![id, owner.to_string(), kind, at, input, output]).unwrap();
        }
        inner
            .db
            .execute(
                "UPDATE requests SET reasoning_output_tokens=12 WHERE id='inside'",
                [],
            )
            .unwrap();
        for action in ["images.generations", "images.edits"] {
            inner.db.execute("INSERT INTO requests(id,account_id,kind,action,started_at,status,input_tokens,output_tokens) VALUES(?1,?2,'inference',?1,90000,'succeeded',5000,5000)", rusqlite::params![action, account.to_string()]).unwrap();
        }
        let window = QuotaWindow {
            bucket: "codex".into(),
            duration_mins: Some(1),
            resets_at: Some(120_000),
            ..Default::default()
        };
        let result = usage(&inner.db, account, &window, 100_000).unwrap();
        assert_eq!(result["totalTokens"], 350);
        assert_eq!(result["requestCount"], 3);
        assert_eq!(result["usageKnownRequests"], 2);
        assert_eq!(
            usage(&inner.db, Uuid::new_v4(), &window, 100_000).unwrap()["totalTokens"],
            0
        );
        assert!(usage(&inner.db, account, &window, 120_000).is_none());
        assert!(usage(&inner.db, account, &window, 59_999).is_none());
        let unknown = QuotaWindow {
            bucket: "other".into(),
            ..window.clone()
        };
        assert!(usage(&inner.db, account, &unknown, 100_000).is_none());
        let missing_bounds = QuotaWindow {
            resets_at: None,
            ..window
        };
        assert!(usage(&inner.db, account, &missing_bounds, 100_000).is_none());
    }
}

#[test]
fn cache_respects_settlement_window_changes_and_clear() {
    let dir = tempfile::tempdir().unwrap();
    let ops = crate::operations::Operations::open(dir.path()).unwrap();
    let id = Uuid::new_v4();
    let db = Connection::open(dir.path().join("operations.sqlite3")).unwrap();
    let now = crate::now_ms();
    let read = |end| {
        let mut batch = UsageBatch::default();
        batch.capture(
            id,
            &[QuotaWindow {
                bucket: "codex".into(),
                duration_mins: Some(1),
                resets_at: Some(end),
                ..Default::default()
            }],
        );
        let mut quota = json!({"windows":[{}]});
        batch.fill(&ops, std::iter::once(&mut quota));
        quota["windows"][0]["usage"].clone()
    };
    let end = now + 30_000;
    assert_eq!(read(end)["requestCount"], 0);
    db.execute("INSERT INTO requests(id,account_id,kind,action,status,started_at) VALUES('a',?1,'inference','responses','running',?2)",
        rusqlite::params![id.to_string(),now as i64-15_000]).unwrap();
    assert_eq!(read(end)["requestCount"], 0);
    assert_eq!(read(end)["totalTokens"], 0);
    db.execute(
        "UPDATE requests SET status='succeeded',input_tokens=10,output_tokens=3",
        [],
    )
    .unwrap();
    assert_eq!(read(end)["totalTokens"], 13);
    db.execute("INSERT INTO requests(id,account_id,kind,action,status,started_at) VALUES('b',?1,'inference','web.search','queued',?2)",
        rusqlite::params![id.to_string(),now as i64-15_000]).unwrap();
    for (status, outcome) in [
        ("queued", None),
        ("running", None),
        ("succeeded", Some("queued")),
        ("succeeded", Some("in_progress")),
    ] {
        db.execute(
            "UPDATE requests SET status=?1,model_outcome=?2 WHERE id='b'",
            rusqlite::params![status, outcome],
        )
        .unwrap();
        let current = read(end);
        assert_eq!(current["requestCount"], 1);
        assert_eq!(current["usageKnownRequests"], 1);
        assert_eq!(current["totalTokens"], 13);
    }
    db.execute(
        "UPDATE requests SET model_outcome='completed' WHERE id='b'",
        [],
    )
    .unwrap();
    let partial = read(end);
    assert_eq!(partial["requestCount"], 2);
    assert_eq!(partial["usageKnownRequests"], 1);
    assert_eq!(partial["totalTokens"], 13);
    db.execute("UPDATE requests SET status='cancelled',model_outcome='cancelled',input_tokens=5,output_tokens=2 WHERE id='b'", []).unwrap();
    assert_eq!(read(end)["totalTokens"], 20);
    assert_eq!(read(now + 55_000)["requestCount"], 0);
    assert!(read(now).is_null());
    ops.clear_request_history().unwrap();
    assert_eq!(read(end)["requestCount"], 0);
}

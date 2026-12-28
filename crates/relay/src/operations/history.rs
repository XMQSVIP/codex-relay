//! Request-history queries, usage aggregation and clearing finished requests.

use super::{Operations, storage};
use crate::error::{Error, Result};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

mod usage;

#[derive(Clone, Default, Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StatsQuery {
    pub records_only: Option<bool>,
    pub summary_only: Option<bool>,
    pub key_id: Option<Uuid>,
    pub key_name: Option<String>,
    pub model: Option<String>,
    pub error_code: Option<String>,
    pub hours: Option<u32>,
    pub from: Option<i64>,
    pub to: Option<i64>,
    pub group_id: Option<Uuid>,
    pub group_name: Option<String>,
    pub account_id: Option<Uuid>,
    pub account_name: Option<String>,
    pub kind: Option<String>,
    pub status: Option<String>,
    pub page: Option<u32>,
    pub page_size: Option<u32>,
}

impl Operations {
    pub fn clear_request_history(&self) -> Result<usize> {
        let mut inner = self.inner.lock().unwrap();
        if inner.draining {
            return Err(Error::new(
                "SERVICE_DRAINING",
                "服务正在退出，请稍后再清空记录。",
            ));
        }
        // Queue promotion and settlement still need their journal rows.
        let transaction = inner.db.transaction().map_err(storage)?;
        let deleted = transaction
            .execute(
                "DELETE FROM requests WHERE status NOT IN ('running','queued')",
                [],
            )
            .map_err(storage)?;
        transaction.commit().map_err(storage)?;
        Ok(deleted)
    }

    pub fn statistics(&self, query: StatsQuery) -> Result<Value> {
        let (from, end, span_ms) = match (query.from, query.to) {
            (Some(from), Some(to)) if query.hours.is_none() && from >= 0 && to >= from => {
                let span = to
                    .checked_sub(from)
                    .and_then(|v| v.checked_add(1))
                    .ok_or_else(|| Error::new("INVALID_INPUT", "统计日期范围无效。"))?;
                (from, to, span)
            }
            (None, None) => {
                let hours = query.hours.unwrap_or(24);
                if ![1, 24, 168, 720].contains(&hours) {
                    return Err(Error::new("INVALID_INPUT", "统计筛选条件无效。"));
                }
                let end = crate::now_ms() as i64;
                let span = i64::from(hours) * 3_600_000;
                (end.saturating_sub(span), end, span)
            }
            _ => {
                return Err(Error::new(
                    "INVALID_INPUT",
                    "请同时提供有效的统计开始和结束时间。",
                ));
            }
        };
        let hours = span_ms / 3_600_000 + i64::from(span_ms % 3_600_000 != 0);
        let page = query.page.unwrap_or(1);
        let page_size = query.page_size.unwrap_or(20);
        if page == 0
            || ![20, 50, 100].contains(&page_size)
            || query.kind.as_ref().is_some_and(|v| {
                ![
                    "management",
                    "diagnostic",
                    "native_check",
                    "inference",
                    "response_access",
                ]
                .contains(&v.as_str())
            })
            || query.status.as_ref().is_some_and(|v| {
                ![
                    "running",
                    "queued",
                    "timed_out",
                    "succeeded",
                    "failed",
                    "rejected",
                    "cancelled",
                    "interrupted",
                ]
                .contains(&v.as_str())
            })
        {
            return Err(Error::new("INVALID_INPUT", "统计筛选条件无效。"));
        }
        if query.summary_only == Some(true) && query.records_only == Some(true) {
            return Err(Error::new("INVALID_INPUT", "统计读取模式冲突。"));
        }
        let reader = self.history_db.lock().unwrap();
        // Include resolved time bounds: relative queries must keep moving.
        let key = serde_json::to_string(&(&query, from, end))?;
        if let Some(result) = self.history_cache.lock().unwrap().get(&reader, &key)? {
            return Ok(result);
        }
        // All aggregates and the page must describe the same committed snapshot.
        let db = reader.unchecked_transaction().map_err(storage)?;
        let group = query.group_id.map(|id| id.to_string());
        let account = query.account_id.map(|id| id.to_string());
        let key_id = query.key_id.map(|id| id.to_string());
        // Desktop diagnostic jobs keep their journal rows for queue tracking and
        // recovery, but are not request history. Apply this before pagination and
        // aggregation so existing rows cannot inflate totals or leave page gaps.
        // Account-scoped diagnostics (such as capability checks) remain visible.
        // Emit only active predicates so SQLite can use the account/key/group
        // time indexes. Values always remain bound parameters, including names.
        let mut filter = "NOT (kind='diagnostic' AND account_id IS NULL AND group_id IS NULL AND action IN ('shared','guard','stream','provider','inspect-provider','doctor','prepare')) AND started_at>=?1 AND started_at<=?2".to_owned();
        let mut values = vec![
            rusqlite::types::Value::Integer(from),
            rusqlite::types::Value::Integer(end),
        ];
        for (column, value, contains) in [
            ("group_id", group, false),
            ("account_id", account, false),
            ("kind", query.kind, false),
            ("status", query.status, false),
            ("key_id", key_id, false),
            ("model", query.model, false),
            ("error_code", query.error_code, false),
            ("key_name", query.key_name, true),
            ("account_name", query.account_name, true),
            ("group_name", query.group_name, true),
        ] {
            if let Some(value) = value {
                values.push(rusqlite::types::Value::Text(value));
                let parameter = values.len();
                if contains {
                    filter.push_str(&format!(" AND instr({column},?{parameter})>0"));
                } else {
                    filter.push_str(&format!(" AND {column}=?{parameter}"));
                }
            }
        }
        let bind: Vec<&dyn rusqlite::ToSql> =
            values.iter().map(|v| v as &dyn rusqlite::ToSql).collect();
        let bind = bind.as_slice();
        let records_only = query.records_only.unwrap_or(false);
        let bucket_ms = span_ms.div_euclid(24) + i64::from(span_ms % 24 != 0);
        let mut aggregates = None;
        let summary = if records_only {
            let count: i64 = db
                .query_row(
                    &format!("SELECT COUNT(*) FROM retained_requests WHERE {filter}"),
                    bind,
                    |r| r.get(0),
                )
                .map_err(storage)?;
            json!({"total":count})
        } else {
            let usage = usage::Usage::read(&db, &filter, bind, from, bucket_ms).map_err(storage)?;
            let summary = usage.summary();
            aggregates = Some(usage);
            summary
        };
        let total_pages = summary["total"]
            .as_u64()
            .unwrap_or(0)
            .div_ceil(u64::from(page_size))
            .max(1);
        let page = u64::from(page).min(total_pages);
        let records = if query.summary_only == Some(true) {
            Vec::new()
        } else {
            // Traverse from the closer end. The order includes id to keep tied
            // timestamps stable, even on a partially filled last page.
            let total = summary["total"].as_u64().unwrap_or(0);
            let start = (page - 1) * u64::from(page_size);
            let limit = (total - start).min(u64::from(page_size));
            let back = total - start - limit;
            let (order, offset) = if back < start {
                ("ASC", back)
            } else {
                ("DESC", start)
            };
            let mut statement=db.prepare(&format!("SELECT id,started_at,kind,action,account_id,account_name,group_id,group_name,status,duration_ms,error_code,wait_ms,key_id,model,input_tokens,output_tokens,native_thread_id,native_turn_id,model_outcome,failure_stage,cleanup_error_code,first_delta_ms,delivery_status,cached_input_tokens,key_name,CASE WHEN finished_at IS NOT NULL THEN MAX(0,finished_at-started_at) END,first_response_ms,reasoning_effort,user_agent,streaming,response_model,parameter_handling,scheduling,subagent_kind,service_tier,response_service_tier,endpoint,client_transport,upstream_transport,reasoning_output_tokens FROM retained_requests WHERE {filter} ORDER BY started_at {order},id {order} LIMIT {limit} OFFSET {offset}")).map_err(storage)?;
            let mut records=statement.query_map(bind,|r| {
            let mut routing = r.get::<_, Option<String>>(32)?
                .and_then(|s| serde_json::from_str::<serde_json::Map<String, Value>>(&s).ok());
            let original_effort = routing.as_mut().and_then(|r| r.remove("originalReasoningEffort"));
            let original_model = routing.as_mut().and_then(|r| r.remove("originalModel"));
            let direct_reason = routing.as_mut().and_then(|r| r.remove("directReason"));
            let compaction_trigger = routing.as_mut().and_then(|r| r.remove("compactionTrigger"));
            let native_execution = routing.as_mut().and_then(|r| r.remove("nativeExecution"));
            let parameter_handling = r.get::<_, Option<String>>(31)?
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .unwrap_or_else(|| json!([]));
            let scheduling = routing.filter(|r| !r.is_empty());
            let mut record = json!({"endpoint":r.get::<_,Option<String>>(36)?,"clientTransport":r.get::<_,Option<String>>(37)?,"upstreamTransport":r.get::<_,Option<String>>(38)?,"id":r.get::<_,String>(0)?,"startedAt":r.get::<_,i64>(1)?,"kind":r.get::<_,String>(2)?,"action":r.get::<_,String>(3)?,"accountId":r.get::<_,Option<String>>(4)?,"accountName":r.get::<_,Option<String>>(5)?,"groupId":r.get::<_,Option<String>>(6)?,"groupName":r.get::<_,Option<String>>(7)?,"status":r.get::<_,String>(8)?,"durationMs":r.get::<_,Option<i64>>(9)?,"errorCode":r.get::<_,Option<String>>(10)?,"waitMs":r.get::<_,Option<i64>>(11)?,"keyId":r.get::<_,Option<String>>(12)?,"model":r.get::<_,Option<String>>(13)?,"inputTokens":r.get::<_,Option<i64>>(14)?,"outputTokens":r.get::<_,Option<i64>>(15)?,"reasoningOutputTokens":r.get::<_,Option<i64>>(39)?,"nativeThreadId":r.get::<_,Option<String>>(16)?,"nativeTurnId":r.get::<_,Option<String>>(17)?,"modelOutcome":r.get::<_,Option<String>>(18)?,"failureStage":r.get::<_,Option<String>>(19)?,"cleanupErrorCode":r.get::<_,Option<String>>(20)?,"firstDeltaMs":r.get::<_,Option<i64>>(21)?,"deliveryStatus":r.get::<_,Option<String>>(22)?,"cachedInputTokens":r.get::<_,Option<i64>>(23)?,"keyName":r.get::<_,Option<String>>(24)?,"totalMs":r.get::<_,Option<i64>>(25)?,"firstResponseMs":r.get::<_,Option<i64>>(26)?,"reasoningEffort":r.get::<_,Option<String>>(27)?,"userAgent":r.get::<_,Option<String>>(28)?,"streaming":r.get::<_,Option<bool>>(29)?,"responseModel":r.get::<_,Option<String>>(30)?,"subagentKind":r.get::<_,Option<String>>(33)?,"serviceTier":r.get::<_,Option<String>>(34)?,"responseServiceTier":r.get::<_,Option<String>>(35)?,"parameterHandling":parameter_handling});
            record["originalReasoningEffort"] = original_effort.unwrap_or(Value::Null);
            record["originalModel"] = original_model.unwrap_or(Value::Null);
            record["directReason"] = direct_reason.unwrap_or(Value::Null);
            record["compactionTrigger"] = compaction_trigger.unwrap_or(Value::Null);
            record["nativeExecution"] = native_execution.unwrap_or(Value::Null);
            record["scheduling"] = json!(scheduling);
            Ok(record)
        }).map_err(storage)?.collect::<std::result::Result<Vec<_>,_>>().map_err(storage)?;
            if back < start {
                records.reverse();
            }
            records
        };
        let mut result = json!({"from":from,"to":end,"hours":hours,"page":page,"pageSize":page_size,"summary":summary,"records":records});
        if let Some(usage) = aggregates {
            usage.attach(&mut result, from, end, bucket_ms);
        }
        self.history_cache.lock().unwrap().put(key, &result);
        Ok(result)
    }
}

#[test]
fn cached_pages_follow_commits_and_reverse_exactly_across_ties() {
    let dir = tempfile::tempdir().unwrap();
    let ops = Operations::open(dir.path()).unwrap();
    let db = rusqlite::Connection::open(dir.path().join("operations.sqlite3")).unwrap();
    let query = |page| StatsQuery {
        from: Some(0),
        to: Some(100),
        page: Some(page),
        records_only: Some(true),
        ..Default::default()
    };
    assert_eq!(ops.statistics(query(1)).unwrap()["summary"]["total"], 0);
    db.execute_batch(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<47)
        INSERT INTO requests(id,kind,action,status,started_at)
        SELECT printf('%03d',i),'inference','responses','succeeded',1 FROM n;",
    )
    .unwrap();
    let ids: Vec<_> = (1..=3)
        .flat_map(|page| {
            ops.statistics(query(page)).unwrap()["records"]
                .as_array()
                .unwrap()
                .clone()
        })
        .map(|v| v["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        ids,
        (1..=47)
            .rev()
            .map(|i| format!("{i:03}"))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        ops.statistics(query(3)).unwrap()["records"]
            .as_array()
            .unwrap()
            .len(),
        7
    );
    db.execute("DELETE FROM requests WHERE id='001'", [])
        .unwrap();
    assert_eq!(
        ops.statistics(query(3)).unwrap()["records"]
            .as_array()
            .unwrap()
            .len(),
        6
    );
    ops.clear_request_history().unwrap();
    assert_eq!(ops.statistics(query(1)).unwrap()["summary"]["total"], 0);
}

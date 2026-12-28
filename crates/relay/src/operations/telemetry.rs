use super::{ClientAccess, Lease, Operations, storage};
use crate::{
    error::{Error, Result},
    execution::{ExecutionOutcome, cancelled, failure_stage},
};
use rusqlite::params;
use serde_json::{Value, json};

impl Lease {
    pub fn finish_execution(
        self,
        outcome: &ExecutionOutcome,
        response_error: Option<&Error>,
    ) -> Result<()> {
        self.finish_observed(outcome, response_error, None, None)
    }

    // Ancillary failures remain visible in the journal without overriding
    // the confirmed model outcome or feeding account isolation.
    pub(crate) fn finish_observed(
        mut self,
        outcome: &ExecutionOutcome,
        response_error: Option<&Error>,
        notice: Option<&Error>,
        native: Option<&crate::execution::NativeExecution>,
    ) -> Result<()> {
        let summary = outcome.model.as_ref().ok();
        if summary.is_some_and(|s| s.outcome == "completed") {
            self.owner.quota_success(self.id);
        }
        let model_error = outcome.model.as_ref().err().cloned().or_else(|| {
            summary
                .filter(|s| !matches!(s.outcome.as_str(), "completed" | "queued" | "in_progress"))
                .map(|s| {
                    Error::new(
                        s.error_code.as_deref().unwrap_or("UPSTREAM_REQUEST_FAILED"),
                        s.error_message.as_deref().unwrap_or("原生请求未完成。"),
                    )
                })
        });
        let completed = summary.is_some_and(|s| s.outcome == "completed");
        let error = model_error
            .as_ref()
            .or(response_error)
            .or_else(|| outcome.cleanup_error.as_ref().filter(|_| !completed));
        let code = error
            .or(outcome.cleanup_error.as_ref())
            .or(notice)
            .map(|e| e.code.as_str())
            .or_else(|| summary.and_then(|s| s.error_code.as_deref()));
        let status = if error.is_some_and(|e| cancelled(&e.code)) {
            "cancelled"
        } else if error.is_some() {
            "failed"
        } else {
            summary.map_or("failed", |s| match s.outcome.as_str() {
                "completed" | "queued" | "in_progress" => "succeeded",
                "cancelled" => "cancelled",
                _ => "failed",
            })
        };
        // An early disconnect may precede the first native summary. A confirmed
        // model terminal still takes precedence over a later delivery error.
        let model_outcome = summary.map_or(status, |s| s.outcome.as_str());
        let native = native.map(|n| json!(n).to_string());
        let mut inner = self.owner.inner.lock().unwrap();
        super::runtime::finished(
            &mut inner,
            &self,
            summary.is_some_and(|s| s.outcome == "completed"),
            model_error.as_ref().map(|e| e.code.as_str()),
        );
        let reasoning = summary
            .and_then(|s| s.usage.as_ref())
            .and_then(|u| u.reasoning_output_tokens)
            .map(|n| n as i64);
        let result=inner.write_request("UPDATE requests SET status=?1,finished_at=?2,duration_ms=?3,error_code=?4,input_tokens=?5,output_tokens=?6,native_thread_id=?7,native_turn_id=?8,model_outcome=?9,failure_stage=?10,cleanup_error_code=?11,first_response_ms=CASE WHEN ?12 IS NULL THEN NULL ELSE MAX(0,?12-started_at) END,first_delta_ms=?18,delivery_status=?13,cached_input_tokens=?15,response_model=?16,response_service_tier=?17,reasoning_output_tokens=?19,
            scheduling=CASE WHEN ?20 IS NULL THEN scheduling ELSE json_set(COALESCE(scheduling,'{}'),'$.nativeExecution',json(?20)) END WHERE id=?14 AND status='running'",
            params![status,crate::now_ms() as i64,self.started.elapsed().as_millis().min(i64::MAX as u128) as i64,code,
                summary.and_then(|s|s.usage.as_ref()).map(|u|u.input_tokens as i64),summary.and_then(|s|s.usage.as_ref()).map(|u|u.output_tokens as i64),
                summary.map(|s|s.thread_id.as_str()),summary.map(|s|s.turn_id.as_str()),model_outcome,
                if model_error.is_some(){code.map(failure_stage)}else if let Some(e)=response_error{Some(failure_stage(&e.code))}else if outcome.cleanup_error.is_some(){Some("cleanup")}else{notice.map(|e|failure_stage(&e.code))},
                outcome.cleanup_error.as_ref().map(|e|e.code.as_str()),summary.and_then(|s|s.first_delta_at).map(|at|at as i64),
                if response_error.is_some(){"failed"}else{"terminal_pending"},self.id.to_string(),summary.and_then(|s|s.usage.as_ref()).and_then(|u|u.cached_input_tokens).map(|n|n as i64),summary.and_then(|s|s.response_model.as_deref()),summary.and_then(|s|s.response_service_tier.as_deref()),summary.and_then(|s|s.model_first_response_ms()),reasoning,native]);
        if result.is_err()
            || response_error.is_some()
            || outcome.cleanup_error.is_some()
            || notice.is_some()
        {
            inner.runtime.scheduling.cancel_home_change(self.id);
        }
        super::scheduler::finished(
            &mut inner,
            self.id,
            summary.is_some_and(|s| s.outcome == "completed"),
            model_error.as_ref().map(|e| e.code.as_str()),
            summary.and_then(|s| s.first_delta_at),
        );
        if result.is_err() {
            inner.storage_healthy = false;
            // Best effort when the full update was rejected. Never leave a
            // live-looking lease if SQLite still permits a smaller failure row.
            let _ = inner.write_request(
                "UPDATE requests SET status='failed',error_code='OPERATIONS_STORAGE',
                 failure_stage='statistics_storage',finished_at=?2,model_outcome=?3,
                 input_tokens=?4,output_tokens=?5,cached_input_tokens=?6,reasoning_output_tokens=?7
                 WHERE id=?1 AND status='running'",
                params![
                    self.id.to_string(),
                    crate::now_ms() as i64,
                    summary.map(|s| s.outcome.as_str()),
                    summary
                        .and_then(|s| s.usage.as_ref())
                        .map(|u| u.input_tokens as i64),
                    summary
                        .and_then(|s| s.usage.as_ref())
                        .map(|u| u.output_tokens as i64),
                    summary
                        .and_then(|s| s.usage.as_ref())
                        .and_then(|u| u.cached_input_tokens)
                        .map(|n| n as i64),
                    reasoning,
                ],
            );
        }
        inner.active.remove(&self.id);
        self.finished = true;
        self.owner.capacity_changed(&inner);
        result.map_err(storage)?;
        drop(inner);
        if let Some(error) = error {
            let _ = self.owner.record_failure_content(
                self.id,
                None,
                &json!({"error":error}),
                "internal",
                None,
            );
        }
        Ok(())
    }
}
impl Operations {
    pub fn record_delivery(&self, id: uuid::Uuid, delivered: bool) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        let result = inner.write_request(
            "UPDATE requests SET delivery_status=?1 WHERE id=?2",
            params![
                if delivered {
                    "handed_off"
                } else {
                    "disconnected"
                },
                id.to_string()
            ],
        );
        if result.is_err() {
            inner.storage_healthy = false;
            inner.changed.notify_waiters();
        }
        result.map_err(storage)?;
        Ok(())
    }
    pub fn client_usage(&self, access: &ClientAccess) -> Result<Value> {
        let (max_concurrency, active, queued) = {
            let inner = self.inner.lock().unwrap();
            let key = super::api_keys::validate_access(&inner, access)?;
            (
                key.max_concurrency,
                inner
                    .active
                    .values()
                    .filter(|a| a.key_id == Some(access.key_id))
                    .count(),
                inner
                    .pending
                    .iter()
                    .filter(|p| p.client.as_ref().is_some_and(|c| c.key_id == access.key_id))
                    .count(),
            )
        };
        let reader = self.history_db.lock().unwrap();
        let db = reader.unchecked_transaction().map_err(storage)?;
        let from = crate::now_ms().saturating_sub(86_400_000);
        let mut stats=db.query_row("SELECT COUNT(*),SUM(input_tokens),SUM(output_tokens),COUNT(input_tokens),COALESCE(SUM(status='succeeded'),0),COALESCE(SUM(status='failed'),0) FROM retained_requests WHERE key_id=?1 AND started_at>=?2",params![access.key_id.to_string(),from as i64],|r|Ok(json!({"requests":r.get::<_,i64>(0)?,"inputTokens":r.get::<_,Option<i64>>(1)?,"outputTokens":r.get::<_,Option<i64>>(2)?,"usageKnownRequests":r.get::<_,i64>(3)?,"succeeded":r.get::<_,i64>(4)?,"failed":r.get::<_,i64>(5)?}))).map_err(storage)?;
        let key_id = access.key_id.to_string();
        let from_ms = from as i64;
        for (name, value) in
            super::inference::usage(&db, "key_id=?1 AND started_at>=?2", &[&key_id, &from_ms])?
                .as_object()
                .unwrap()
        {
            stats[name] = value.clone();
        }
        Ok(
            json!({"keyId":access.key_id,"from":from,"to":crate::now_ms(),"summary":stats,"active":active,"queued":queued,"maxConcurrency":max_concurrency}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_request_keeps_native_facts_separate_from_routing() {
        let dir = tempfile::tempdir().unwrap();
        let ops = Operations::open(dir.path()).unwrap();
        let lease = ops
            .begin(None, None, "inference", "responses", true)
            .unwrap();
        ops.inner
            .lock()
            .unwrap()
            .write_request(
                "UPDATE requests SET scheduling=?1 WHERE id=?2",
                params![
                    json!({"originalModel":"alias","mode":"balanced"}).to_string(),
                    lease.request_id().to_string()
                ],
            )
            .unwrap();
        let native = crate::execution::NativeExecution {
            thread: "rebuilt",
            reason: "history_changed",
            auto_compaction: false,
            compaction_unfinished: true,
            rebuild: Some(crate::execution::Rebuild {
                history_items: 8,
                injected_items: 7,
                has_audio: true,
                has_images: false,
            }),
        };
        let outcome = ExecutionOutcome::failed(Error::new("REQUEST_CANCELLED", "fixture"));
        lease
            .finish_observed(&outcome, None, None, Some(&native))
            .unwrap();
        let stats = ops.statistics(Default::default()).unwrap();
        let row = &stats["records"][0];
        assert_eq!(row["originalModel"], "alias");
        assert_eq!(row["scheduling"], json!({"mode":"balanced"}));
        assert_eq!(row["nativeExecution"], json!(native));
        assert_eq!(row["status"], "cancelled");
    }

    #[test]
    fn missing_summary_distinguishes_early_disconnect_from_failure() {
        for (code, expected) in [
            ("REQUEST_CANCELLED", "cancelled"),
            ("STREAM_CONSUMER_CLOSED", "cancelled"),
            ("RPC_TIMEOUT", "failed"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let ops = Operations::open(dir.path()).unwrap();
            let lease = ops
                .begin(None, None, "inference", "responses", true)
                .unwrap();
            let outcome = ExecutionOutcome::failed(Error::new(code, "fixture"));
            lease.finish_execution(&outcome, None).unwrap();
            let stats = ops.statistics(Default::default()).unwrap();
            let row = &stats["records"][0];
            assert_eq!(row["status"], expected);
            assert_eq!(row["modelOutcome"], expected);
            assert_eq!(row["errorCode"], code);
            assert!(row["inputTokens"].is_null());
            assert_eq!(ops.snapshot()["active"], 0);
        }
    }
}

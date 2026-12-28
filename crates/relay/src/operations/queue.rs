//! Queue inspection, cancellation, shutdown and waiter claim/drop lifecycle.

use super::{Active, Inner, Lease, Operations, Waiter, storage};
use crate::error::{Error, Result};
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use uuid::Uuid;

#[derive(Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QueueQuery {
    pub group_id: Option<Uuid>,
    pub account_id: Option<Uuid>,
    pub page: Option<u32>,
}

impl Operations {
    // Keep policy broadcasts separate from ordinary slot turnover. A single
    // permit survives a wake racing with waiter registration. The recipient
    // still verifies ordering, authorization and capacity under the same lock.
    pub(super) fn capacity_changed(&self, inner: &Inner) {
        self.idle.notify_waiters();
        if !inner.storage_healthy {
            inner.changed.notify_waiters();
        } else {
            if let Some(next) = Self::next_waiter(inner) {
                next.wake.notify_one();
            }
            inner.runtime.model_trace.wake_after_maintenance();
        }
    }

    pub fn queue(&self, query: QueueQuery) -> Result<Value> {
        let page = query.page.unwrap_or(1);
        if page == 0 || page > 10000 {
            return Err(Error::new("INVALID_INPUT", "队列页码无效。"));
        }
        let offset = (page as usize - 1) * 50;
        let (total, queued, items) = {
            let inner = self.inner.lock().unwrap();
            let mut items = Vec::new();
            let mut total = 0;
            for (index, p) in inner.pending.iter().enumerate() {
                if query.group_id.is_some_and(|id| p.group != Some(id))
                    || query.account_id.is_some_and(|id| p.account != Some(id))
                {
                    continue;
                }
                if total >= offset && items.len() < 50 {
                    items.push((
                        index + 1,
                        p.id,
                        p.account,
                        p.group,
                        p.started,
                        p.deadline,
                        p.display.clone(),
                    ));
                }
                total += 1;
            }
            (total, inner.pending.len(), items)
        };
        let records:Vec<_> = items.into_iter().map(|(position,id,account,group,started,deadline,labels)| {
            json!({"id":id,"position":position,"startedAt":labels.started_at,"kind":labels.kind,"action":labels.action,
              "accountId":account,"accountName":labels.account,"groupId":group,"groupName":labels.group,
              "waitMs":started.elapsed().as_millis().min(i64::MAX as u128) as i64,
              "remainingMs":deadline.saturating_duration_since(tokio::time::Instant::now()).as_millis().min(i64::MAX as u128) as i64})
        }).collect();
        Ok(json!({"total":total,"totalQueued":queued,"page":page,"pageSize":50,"records":records}))
    }
    pub fn cancel_queued(&self, id: Uuid) -> Result<Value> {
        let mut inner = self.inner.lock().unwrap();
        if let Some(pending) = inner.pending.iter().find(|p| p.id == id).cloned() {
            let result = inner.write_request("UPDATE requests SET status='cancelled',finished_at=?1,wait_ms=?2,error_code='REQUEST_CANCELLED' WHERE id=?3 AND status='queued'", params![crate::now_ms() as i64,pending.started.elapsed().as_millis().min(i64::MAX as u128) as i64,id.to_string()]);
            if result.is_err() {
                inner.storage_healthy = false;
                inner.changed.notify_waiters();
            }
            result.map_err(storage)?;
            pending
                .cancellation
                .set(Error::new(
                    "REQUEST_CANCELLED",
                    "排队请求已由管理员取消，未派发原生操作。",
                ))
                .ok();
            inner.pending.retain(|p| p.id != id);
            pending.wake.notify_one();
            self.capacity_changed(&inner);
            return Ok(json!({"id":id,"status":"cancelled","alreadyCancelled":false}));
        }
        let status: Option<String> = inner
            .db
            .query_row(
                "SELECT status FROM retained_requests WHERE id=?1",
                [id.to_string()],
                |r| r.get(0),
            )
            .optional()
            .map_err(storage)?;
        match status.as_deref() {
            Some("cancelled") => Ok(json!({"id":id,"status":"cancelled","alreadyCancelled":true})),
            Some(_) => Err(Error::new(
                "REQUEST_NOT_QUEUED",
                "请求已开始执行或已结束，无法取消排队；请刷新队列。",
            )),
            None => Err(Error::new("NOT_FOUND", "请求不存在。")),
        }
    }
    pub fn start_shutdown(&self) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        inner.draining = true;
        let _ = inner.route_changes.send(super::RouteChange::Shutdown);
        let pending: Vec<_> = inner.pending.iter().cloned().collect();
        let persisted = (|| -> rusqlite::Result<()> {
            let transaction = inner.db.transaction()?;
            for p in &pending {
                transaction.execute("UPDATE requests SET status='cancelled',finished_at=?1,wait_ms=?2,error_code='SERVICE_SHUTDOWN' WHERE id=?3 AND status='queued'",params![crate::now_ms() as i64,p.started.elapsed().as_millis().min(i64::MAX as u128) as i64,p.id.to_string()])?;
            }
            transaction.commit()
        })();
        // Shutdown must release waiters even if the journal is unavailable.
        for p in pending {
            p.cancellation
                .set(Error::new(
                    "SERVICE_SHUTDOWN",
                    "服务正在退出，排队请求未派发。",
                ))
                .ok();
        }
        inner.pending.clear();
        if persisted.is_err() {
            inner.storage_healthy = false;
        }
        inner.changed.notify_waiters();
        persisted.map_err(storage)
    }
}

impl Waiter {
    fn finish_locked(&mut self, inner: &mut Inner, status: &str, error: &str) -> Result<()> {
        inner.pending.retain(|p| p.id != self.id);
        self.finished = true;
        let result = inner.write_request("UPDATE requests SET status=?1,finished_at=?2,wait_ms=?3,error_code=?4 WHERE id=?5 AND status='queued'", params![status,crate::now_ms() as i64,self.started.elapsed().as_millis().min(i64::MAX as u128) as i64,error,self.id.to_string()]);
        if result.is_err() {
            inner.storage_healthy = false;
        }
        self.owner.capacity_changed(inner);
        result.map_err(storage)?;
        Ok(())
    }
    fn try_claim(&mut self) -> Result<Option<Lease>> {
        let owner = self.owner.clone();
        let mut inner = owner.inner.lock().unwrap();
        if let Some(error) = self.cancellation.get() {
            self.finished = true;
            return Err(error.clone());
        }
        let pending = inner
            .pending
            .iter()
            .find(|p| p.id == self.id)
            .cloned()
            .ok_or_else(|| Error::new("QUEUE_STATE", "等待请求已结束。"))?;
        let selected = Operations::select(
            &inner,
            pending.account,
            pending.group,
            true,
            pending.client.as_ref(),
            pending.routing.as_ref(),
            pending.slot,
        );
        let error = if !inner.storage_healthy {
            Some(Error::new(
                "OPERATIONS_STORAGE",
                "统计写入失败，请检查磁盘并重启服务。",
            ))
        } else if tokio::time::Instant::now() >= self.deadline {
            Some(Error::new(
                "QUEUE_TIMEOUT",
                "等待并发额度超时，请稍后重试。",
            ))
        } else {
            match &selected {
                Err(e) => Some(e.clone()),
                Ok(s) => s
                    .rejection
                    .as_ref()
                    .filter(|e| e.code != "CONCURRENCY_LIMIT")
                    .cloned()
                    .or_else(|| s.cooldown_error(self.deadline)),
            }
        };
        if let Some(error) = error {
            self.finish_locked(
                &mut inner,
                if error.code == "QUEUE_TIMEOUT" {
                    "timed_out"
                } else {
                    "rejected"
                },
                &error.code,
            )?;
            return Err(error);
        }
        let mut selected = selected?;
        // A capacity-blocked waiter cannot claim anything, regardless of queue
        // order. Avoid revalidating/routing the entire queue on every wakeup.
        // Errors and deadlines above must still be processed while saturated.
        let now = tokio::time::Instant::now();
        if selected.rejection.is_some()
            || selected.waiting_for_home(pending.affinity_until)
            || Operations::first_eligible(&inner) != Some(self.id)
        {
            // Capacity release, cancellation and policy changes wake waiters.
            // Keep a safety check for time-dependent changes, never sleeping
            // past the key expiry or the original queue deadline.
            let next = selected
                .cooldown
                .map(|b| b.until)
                .filter(|at| *at > now)
                .unwrap_or(now + Duration::from_secs(2));
            self.check_at = self.deadline.min(next);
            if let Some(at) = selected.recovery_at {
                self.check_at = self.check_at.min(at);
            }
            // Arm this even while all slots are full. If another account
            // frees up first, the eligibility scan skips us until this timer.
            if pending.affinity_until > now {
                self.check_at = self.check_at.min(pending.affinity_until);
            }
            if let Some(expiry) = selected.key_expiry {
                let delay = Duration::from_millis(expiry.saturating_sub(crate::now_ms()));
                self.check_at = self.check_at.min(now + delay);
            }
            return Ok(None);
        }
        if pending.display.kind == "response_access" {
            selected.scheduling = None;
        }
        let provider = selected.account.as_ref().and_then(|a| a.route.clone());
        let account_id = selected.account.as_ref().map(|a| a.id);
        let group_id = selected.group.as_ref().map(|g| g.id);
        let probe =
            account_id.filter(|_| pending.client.is_some() && pending.display.kind == "inference");
        let result = super::quota::journal(
            &mut inner,
            probe,
            self.id,
            "UPDATE requests SET status='running',wait_ms=?1,account_id=?2,account_name=?3,scheduling=?5,group_id=?6,group_name=?7 WHERE id=?4 AND status='queued'",
            params![
                self.started.elapsed().as_millis().min(i64::MAX as u128) as i64,
                account_id.map(|id| id.to_string()),
                selected.account.map(|a| a.name),
                self.id.to_string(),
                super::admission::routing_snapshot(
                    pending
                        .routing
                        .as_ref()
                        .and_then(|r| r.original_model.as_deref()),
                    pending
                        .routing
                        .as_ref()
                        .and_then(|r| r.original_reasoning_effort.as_deref()),
                    pending.routing.as_ref().and_then(|r| r.compaction),
                    selected.scheduling.as_ref()
                ),
                group_id.map(|g| g.to_string()),
                selected.group.as_ref().map(|g| &g.name)
            ],
        );
        if let Err(e) = result {
            inner.storage_healthy = false;
            self.finish_locked(&mut inner, "rejected", &e.code)?;
            return Err(e);
        }
        inner.pending.retain(|p| p.id != self.id);
        if pending.display.kind != "response_access"
            && let (Some(a), Some(g)) = (account_id, group_id)
        {
            inner.cursor.insert(g, a);
        }
        if pending.client.is_some() {
            super::rate_limit::claim(&mut inner, account_id, self.id);
            super::isolation::claim(&mut inner, account_id, self.id);
        }
        if let (Some(access), Some(request), Some(account), Some(decision)) = (
            &pending.client,
            &pending.routing,
            account_id,
            &selected.scheduling,
        ) {
            super::scheduler::admitted(
                &mut inner,
                self.id,
                access.scope(group_id.unwrap()),
                request,
                account,
                decision,
            );
        }
        inner.active.insert(
            self.id,
            Active {
                account: account_id,
                group: group_id,
                slot: Some(pending.slot),
                key_id: pending.client.as_ref().map(|access| access.key_id),
                stale_proxy: false,
            },
        );
        self.finished = true;
        owner.capacity_changed(&inner);
        Ok(Some(Lease {
            group_id,
            journaled: true,
            model: pending.routing.map(|r| r.model),
            retry_after: None,
            provider,
            owner: owner.clone(),
            id: self.id,
            started: Instant::now(),
            account_id,
            finished: false,
        }))
    }
    pub(super) async fn wait(mut self) -> Result<Lease> {
        loop {
            let changed = self.owner.changed.clone();
            let notified = changed.notified();
            tokio::pin!(notified);
            // Register before inspecting capacity so completion cannot be lost between check and await.
            notified.as_mut().enable();
            if let Some(lease) = self.try_claim()? {
                return Ok(lease);
            }
            tokio::select! { _ = self.wake.notified() => {}, _ = notified => {}, _ = tokio::time::sleep_until(self.check_at) => {} }
        }
    }
}
impl Drop for Waiter {
    fn drop(&mut self) {
        if !self.finished && self.cancellation.get().is_none() {
            let owner = self.owner.clone();
            let mut inner = owner.inner.lock().unwrap();
            let _ = self.finish_locked(&mut inner, "cancelled", "REQUEST_CANCELLED");
        }
    }
}

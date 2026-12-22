//! A native ephemeral thread has no rollout. Keep bounded checkpoints inside
//! this connection only. Never accept a path, a foreign thread or injected data.
use super::{invalid, verify_policy};
use crate::{
    error::{Error, Result},
    provider::Provider,
    rpc::Rpc,
    streaming::Usage,
};
use serde_json::{Value, json};
use std::{borrow::Cow, collections::HashMap, sync::Arc};

#[derive(Clone)]
struct Turn {
    id: String,
    status: &'static str,
    // Only used for branching while the entire raw transcript is intact.
    end: usize,
}

#[derive(Clone, Default)]
struct Log {
    turns: Vec<Turn>,
    items: Vec<Arc<Value>>,
    replay_incomplete: bool,
    model: String,
    visible: Vec<(String, Arc<Value>)>,
    archived: bool,
    order: usize,
    saw_environment: bool,
}

#[derive(Default)]
pub(super) struct History {
    branches: HashMap<String, Log>,
    usage: HashMap<String, Usage>,
    retained: usize,
    created: usize,
}

// Serialize only the requested page. Media can occupy most of the history budget.
fn page<T>(
    mut rows: Vec<(&str, T)>,
    p: &Value,
    mut project: impl FnMut(&str, T) -> Value,
) -> Result<Value> {
    let limit = p["limit"].as_u64().unwrap_or(20).clamp(1, 100) as usize;
    if p["sortDirection"] != "asc" {
        rows.reverse();
    }
    let start = if p["cursor"].is_null() {
        0
    } else {
        rows.iter()
            .position(|(id, _)| p["cursor"] == *id)
            .ok_or_else(invalid)?
    };
    let cursor = rows.get(start + limit).map(|(id, _)| *id);
    let items = rows
        .into_iter()
        .skip(start)
        .take(limit)
        .map(|(id, v)| project(id, v))
        .collect();
    let mut result = json!({"nextCursor":cursor});
    result["data"] = Value::Array(items);
    Ok(result)
}
impl History {
    pub(super) fn open(&mut self, id: &str, model: &str) {
        self.created += 1;
        self.branches.insert(
            id.into(),
            Log {
                model: model.into(),
                order: self.created,
                ..Default::default()
            },
        );
    }
    pub(super) fn record(&mut self, thread: &str, turn: &str, model: &str, event: &Value) {
        let log = self.branches.entry(thread.to_owned()).or_default();
        if log.model != model && !log.items.is_empty() {
            log.replay_incomplete = true;
        }
        log.model = model.into();
        let p = &event["params"];
        match event["method"].as_str() {
            Some("item/completed") if p["turnId"] == turn && p["item"]["id"].is_string() => {
                let item = &p["item"];
                let size = crate::media::json_size(item)
                    .unwrap_or(usize::MAX)
                    .saturating_add(turn.len());
                if self.retained.saturating_add(size) > crate::media::BODY_LIMIT
                    || log.visible.len() >= crate::media::HISTORY_COUNT
                {
                    log.replay_incomplete = true;
                } else {
                    self.retained += size;
                    log.visible.push((turn.into(), Arc::new(item.clone())));
                }
            }
            Some("thread/compacted") => log.replay_incomplete = true,
            Some("rawResponseItem/completed") if p["turnId"] == turn => {
                let item = &p["item"];
                // thread/start emits fresh tools, developer instructions and one
                // environment preamble. Never inject those again into a branch.
                if log.items.is_empty() && log.turns.is_empty() {
                    if item["type"] == "additional_tools" || item["role"] == "developer" {
                        return;
                    }
                    if !log.saw_environment
                        && item["role"] == "user"
                        && item["content"][0]["text"]
                            .as_str()
                            .is_some_and(|s| s.starts_with("<environment_context>"))
                    {
                        log.saw_environment = true;
                        return;
                    }
                }
                let size = crate::media::json_size(item).unwrap_or(usize::MAX);
                if log.replay_incomplete
                    || self.retained.saturating_add(size) > crate::media::BODY_LIMIT
                    || log.items.len() >= crate::media::HISTORY_COUNT
                    || matches!(
                        item["type"].as_str(),
                        Some("compaction" | "context_compaction")
                    )
                {
                    log.replay_incomplete = true;
                    return;
                }
                self.retained += size;
                log.items.push(Arc::new(item.clone()));
            }
            Some("turn/completed") => {
                // Losing replay eligibility must not hide the current or later
                // turns from thread/read, thread/turns/list or thread/items/list.
                let status = match p["turn"]["status"].as_str() {
                    Some("completed") => "completed",
                    Some("interrupted") => "interrupted",
                    Some("failed") => "failed",
                    _ => {
                        log.replay_incomplete = true;
                        return;
                    }
                };
                if status != "completed" || log.items.len() == log.turns.last().map_or(0, |t| t.end)
                {
                    log.replay_incomplete = true;
                }
                if log.turns.len() >= crate::media::HISTORY_COUNT
                    || self.retained.saturating_add(turn.len()) > crate::media::BODY_LIMIT
                {
                    log.replay_incomplete = true;
                    return;
                }
                self.retained += turn.len();
                log.turns.push(Turn {
                    id: turn.into(),
                    status,
                    end: log.items.len(),
                });
            }
            _ => {}
        }
    }
    pub(super) fn usage(&mut self, thread: &str, total: Usage) -> Result<Usage> {
        self.usage.insert(thread.into(), total);
        let mut values = self.usage.values();
        let mut sum = values.next().unwrap().clone();
        for value in values {
            sum.accumulate(value.clone())?;
        }
        Ok(sum)
    }
    pub(super) fn resume(&self, id: &str) -> Result<String> {
        self.branches
            .get(id)
            .filter(|b| !b.archived)
            .map(|b| b.model.clone())
            .ok_or_else(invalid)
    }
    pub(super) fn model(&self, id: &str) -> Result<String> {
        self.branches
            .get(id)
            .map(|l| l.model.clone())
            .ok_or_else(invalid)
    }
    pub(super) fn archived(&self, id: &str) -> bool {
        self.branches.get(id).is_some_and(|l| l.archived)
    }
    pub(super) fn archive(&mut self, id: &str, archived: bool) -> Result<Value> {
        self.branches.get_mut(id).ok_or_else(invalid)?.archived = archived;
        if archived {
            Ok(json!({}))
        } else {
            Ok(json!({"thread":self.summary(id)?}))
        }
    }
    pub(super) fn list(&self, method: &str, id: &str, p: &Value) -> Result<Value> {
        let log = self.branches.get(id).ok_or_else(invalid)?;
        match method {
            "thread/list" => {
                super::options::fields(p, &["archived", "cursor", "limit", "sortDirection"])?;
                let mut rows = self
                    .branches
                    .iter()
                    .filter(|(_, l)| l.archived == (p["archived"] == true))
                    .map(|(id, l)| (id.as_str(), l))
                    .collect::<Vec<_>>();
                rows.sort_by_key(|(_, l)| l.order);
                page(
                    rows,
                    p,
                    |id, l| json!({"id":id,"ephemeral":true,"model":l.model,"turns":[]}),
                )
            }
            "thread/turns/list" => {
                super::options::fields(
                    p,
                    &[
                        "itemsView",
                        "cursor",
                        "limit",
                        "sortDirection",
                        "deferImages",
                    ],
                )?;
                if p["deferImages"] == true {
                    return Err(invalid());
                }
                let mut visible = HashMap::<&str, Vec<&Value>>::new();
                let loaded = p["itemsView"] != "notLoaded";
                if loaded {
                    for (turn, item) in &log.visible {
                        visible.entry(turn).or_default().push(item.as_ref());
                    }
                }
                let rows = log
                    .turns
                    .iter()
                    .map(|turn| (turn.id.as_str(), turn.status))
                    .collect();
                page(rows, p, |turn, status| {
                    let items = visible.remove(turn).unwrap_or_default();
                    json!({"id":turn,"status":status,"items":items,"itemsView":if loaded{"full"}else{"notLoaded"},"error":null})
                })
            }
            "thread/items/list" => {
                super::options::fields(
                    p,
                    &[
                        "turnId",
                        "cursor",
                        "limit",
                        "sortDirection",
                        "deferImages",
                        "deferOutput",
                    ],
                )?;
                if p["deferImages"] == true
                    || p["deferOutput"] == true
                    || !p["turnId"].is_null() && !log.turns.iter().any(|t| p["turnId"] == t.id)
                {
                    return Err(invalid());
                }
                let rows = log
                    .visible
                    .iter()
                    .filter(|(t, _)| p["turnId"].is_null() || p["turnId"] == *t)
                    .filter_map(|(_, v)| Some((v["id"].as_str()?, v.as_ref())))
                    .collect();
                page(rows, p, |_, v| v.clone())
            }
            _ => Err(invalid()),
        }
    }
    pub(super) fn summary(&self, id: &str) -> Result<Value> {
        let log = self.branches.get(id).ok_or_else(invalid)?;
        Ok(
            json!({"id":id,"ephemeral":true,"turns":log.turns.iter().map(|turn|json!({"id":turn.id,"status":turn.status})).collect::<Vec<_>>(),"canFork":!log.replay_incomplete && !log.archived && self.created<8}),
        )
    }
    pub(super) async fn branch(
        &mut self,
        rpc: &Rpc,
        provider: &Provider,
        mut start: Value,
        source: &str,
        p: &Value,
        revert: bool,
    ) -> Result<String> {
        let mut log = self.branches.get(source).ok_or_else(invalid)?.clone();
        if log.replay_incomplete || self.created >= 8 {
            return Err(Error::new(
                "NATIVE_HISTORY_UNAVAILABLE",
                "只能从完整且未压缩的已完成轮次创建分支，每个连接最多 8 个线程。",
            ));
        }
        if !p["beforeTurnId"].is_null() && !p["lastTurnId"].is_null() {
            return Err(invalid());
        }
        let cut = if !p["beforeTurnId"].is_null() {
            log.turns
                .iter()
                .position(|t| p["beforeTurnId"] == t.id)
                .ok_or_else(invalid)?
        } else if revert {
            return Err(invalid());
        } else if !p["lastTurnId"].is_null() {
            log.turns
                .iter()
                .position(|t| p["lastTurnId"] == t.id)
                .ok_or_else(invalid)?
                + 1
        } else {
            log.turns.len()
        };
        log.turns.truncate(cut);
        log.saw_environment = false;
        let turns = log
            .turns
            .iter()
            .map(|t| t.id.as_str())
            .collect::<std::collections::HashSet<_>>();
        log.visible
            .retain(|(turn, _)| turns.contains(turn.as_str()));
        log.items.truncate(log.turns.last().map_or(0, |t| t.end));
        let mut provider = provider.clone();
        provider.model.clone_from(&log.model);
        start["model"] = json!(provider.model);
        let started = rpc.request("thread/start", start).await?;
        verify_policy(&started, &provider)?;
        let next = started["thread"]["id"]
            .as_str()
            .filter(|s| !s.is_empty() && !self.branches.contains_key(*s))
            .ok_or_else(invalid)?
            .to_owned();
        // Import only recorded items, without starting a turn or re-running tools.
        for items in log.items.chunks(64) {
            rpc.inject_items(
                &next,
                items.iter().map(|v| Cow::Borrowed(v.as_ref())).collect(),
            )
            .await?;
        }
        self.created += 1;
        log.order = self.created;
        self.branches.insert(next.clone(), log);
        if revert {
            self.branches.remove(source);
            let _ = rpc
                .request("thread/unsubscribe", json!({"threadId":source}))
                .await;
        }
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn later_turns_remain_queryable_when_replay_becomes_unavailable() {
        for first in ["completed", "interrupted", "failed", "compacted"] {
            let mut history = History::default();
            history.open("t", "model");
            let first_status = if first == "compacted" {
                "completed"
            } else {
                first
            };
            for (id, status) in [("one", first_status), ("two", "completed")] {
                let mut record = |event| history.record("t", id, "model", &event);
                if id == "one" && first == "compacted" {
                    record(json!({"method":"thread/compacted","params":{"threadId":"t"}}));
                }
                record(
                    json!({"method":"rawResponseItem/completed","params":{"turnId":id,
                    "item":{"type":"message","role":"user","content":[{"type":"input_text","text":id}]}}}),
                );
                record(json!({"method":"item/completed","params":{"turnId":id,
                    "item":{"type":"agentMessage","id":format!("reply-{id}"),"text":id}}}));
                record(
                    json!({"method":"turn/completed","params":{"turn":{"id":id,"status":status}}}),
                );
            }
            let read = history.summary("t").unwrap();
            assert_eq!(read["canFork"], first == "completed");
            assert_eq!(
                read["turns"],
                json!([{"id":"one","status":first_status},{"id":"two","status":"completed"}])
            );
            let page = history
                .list("thread/turns/list", "t", &json!({"limit":1}))
                .unwrap();
            assert_eq!(page["data"][0]["id"], "two");
            assert_eq!(page["data"][0]["items"][0]["id"], "reply-two");
            let older = history
                .list(
                    "thread/turns/list",
                    "t",
                    &json!({"cursor":page["nextCursor"]}),
                )
                .unwrap();
            assert_eq!(older["data"][0]["status"], first_status);
            let items = history
                .list("thread/items/list", "t", &json!({"turnId":"two"}))
                .unwrap();
            assert_eq!(items["data"], page["data"][0]["items"]);
        }
    }
}

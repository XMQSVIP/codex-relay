//! Native Codex queues require persistent threads. Keep the same operations
//! connection-local and dequeue only on explicit start, under the live lease.
use super::{Feature, invalid, validate_parts};
use crate::error::{Error, Result};
use serde_json::{Value, json};
use std::collections::HashSet;
use uuid::Uuid;

#[derive(Default)]
pub(super) struct Queue {
    entries: Vec<Value>,
    bytes: usize,
}
fn position(entries: &[Value], id: &Value) -> Result<usize> {
    entries
        .iter()
        .position(|e| e["id"] == *id)
        .ok_or_else(invalid)
}
impl Queue {
    pub(super) fn empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub(super) fn edit(&mut self, method: &str, p: &Value, features: &[Feature]) -> Result<Value> {
        let id = &p["queuedSubmissionId"];
        match method {
            "thread/queue/add" | "thread/queue/update" => {
                let update = method.ends_with("/update");
                let index = if update {
                    Some(position(&self.entries, id)?)
                } else {
                    None
                };
                let client = match index {
                    Some(i) => &self.entries[i]["clientUserMessageId"],
                    None => &p["clientUserMessageId"],
                };
                if !client
                    .as_str()
                    .is_some_and(|s| !s.is_empty() && s.len() <= 256)
                    || (!update
                        && self
                            .entries
                            .iter()
                            .any(|e| e["clientUserMessageId"] == *client))
                {
                    return Err(invalid());
                }
                validate_parts(&p["input"], features, false)?;
                let old = index.map_or(Ok(0), |i| crate::media::json_size(&self.entries[i]))?;
                let entry = json!({"id":index.map(|i|self.entries[i]["id"].clone()).unwrap_or_else(||json!(Uuid::new_v4())),"clientUserMessageId":client,"input":p["input"]});
                let size = self.bytes - old + crate::media::json_size(&entry)?;
                if size > crate::media::BODY_LIMIT || (!update && self.entries.len() >= 64) {
                    return Err(Error::new(
                        "QUEUE_FULL",
                        "本线程最多暂存 64 条待发消息，共 32 MiB。",
                    ));
                }
                self.bytes = size;
                if let Some(i) = index {
                    self.entries[i] = entry.clone();
                } else {
                    self.entries.push(entry.clone());
                }
                Ok(json!({"queuedSubmission":entry}))
            }
            "thread/queue/delete" => {
                let i = position(&self.entries, id)?;
                self.bytes -= crate::media::json_size(&self.entries.remove(i))?;
                Ok(json!({"deleted":true}))
            }
            "thread/queue/list" => {
                let start = if p["cursor"].is_null() {
                    0
                } else {
                    position(&self.entries, &p["cursor"])?
                };
                let limit = p["limit"].as_u64().unwrap_or(64).clamp(1, 64) as usize;
                let end = (start + limit).min(self.entries.len());
                Ok(
                    json!({"data":&self.entries[start..end],"nextCursor":self.entries.get(end).map(|e|&e["id"])}),
                )
            }
            "thread/queue/reorder" => {
                let ids = p["queuedSubmissionIds"]
                    .as_array()
                    .filter(|ids| ids.len() == self.entries.len())
                    .ok_or_else(invalid)?;
                let indices = ids
                    .iter()
                    .map(|id| position(&self.entries, id))
                    .collect::<Result<Vec<_>>>()?;
                if indices.iter().collect::<HashSet<_>>().len() != indices.len() {
                    return Err(invalid());
                }
                self.entries = indices
                    .into_iter()
                    .map(|i| self.entries[i].take())
                    .collect();
                Ok(json!({}))
            }
            _ => Err(invalid()),
        }
    }
    pub(super) fn start(&mut self, p: &Value) -> Result<Value> {
        let index = if p["queuedSubmissionId"].is_null() {
            0
        } else {
            position(&self.entries, &p["queuedSubmissionId"])?
        };
        if self.entries.is_empty() {
            return Err(invalid());
        }
        let mut entry = self.entries.remove(index);
        self.bytes -= crate::media::json_size(&entry)?;
        entry.as_object_mut().unwrap().remove("id");
        Ok(entry)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn queue_is_local_and_reordering_is_atomic() {
        let mut q = Queue::default();
        let mut ids = vec![];
        for client in ["a", "b"] {
            let v = q
                .edit(
                    "thread/queue/add",
                    &json!({"input":[{"type":"text","text":client}],"clientUserMessageId":client}),
                    &[],
                )
                .unwrap();
            ids.push(v["queuedSubmission"]["id"].clone());
        }
        assert!(
            q.edit(
                "thread/queue/reorder",
                &json!({"queuedSubmissionIds":[ids[1],ids[1]]}),
                &[]
            )
            .is_err()
        );
        assert_eq!(q.entries[0]["id"], ids[0]);
        ids.reverse();
        q.edit(
            "thread/queue/reorder",
            &json!({"queuedSubmissionIds":ids}),
            &[],
        )
        .unwrap();
        assert!(
            Queue::default()
                .start(&json!({"queuedSubmissionId":ids[0]}))
                .is_err()
        );
        q.edit(
            "thread/queue/update",
            &json!({"queuedSubmissionId":ids[0],"input":[{"type":"text","text":"edited"}]}),
            &[],
        )
        .unwrap();
        assert_eq!(q.start(&json!({})).unwrap()["input"][0]["text"], "edited");
        q.edit(
            "thread/queue/delete",
            &json!({"queuedSubmissionId":ids[1]}),
            &[],
        )
        .unwrap();
        assert!(q.empty());
        assert_eq!(q.bytes, 0);
    }
}

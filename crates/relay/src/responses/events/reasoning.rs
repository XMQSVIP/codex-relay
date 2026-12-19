use super::{Output, opaque_fields, protocol};
use crate::{error::Result, responses::request};
use serde_json::{Value, json};

impl Output {
    fn reasoning(&mut self, id: &str, out: &mut Vec<Value>) -> Result<usize> {
        if let Some(&i) = self.positions.get(id) {
            if self.items[i]["type"] != "reasoning" {
                return Err(protocol());
            }
            return Ok(i);
        }
        let i = self.items.len();
        self.positions.insert(id.into(), i);
        let item = json!({"type":"reasoning","id":id,"summary":[]});
        out.push(
            self.event(json!({"type":"response.output_item.added","output_index":i,"item":item})),
        );
        self.items.push(item);
        self.check_budget()?;
        Ok(i)
    }
    fn reasoning_delta(
        &mut self,
        i: usize,
        n: usize,
        delta: &str,
        out: &mut Vec<Value>,
    ) -> Result<()> {
        let id = self.items[i]["id"].clone();
        let summary = self.items[i]["summary"]
            .as_array_mut()
            .ok_or_else(protocol)?;
        if n > summary.len() || n >= crate::media::HISTORY_COUNT {
            return Err(protocol());
        }
        if n == summary.len() {
            let part = json!({"type":"summary_text","text":""});
            self.encoded_bytes += crate::media::json_size(&part)? + usize::from(n != 0);
            summary.push(part);
            out.push(self.event(json!({"type":"response.reasoning_summary_part.added","item_id":id,"output_index":i,"summary_index":n,"part":{"type":"summary_text","text":""}})));
        }
        if !delta.is_empty() {
            let Some(Value::String(text)) = self.items[i]["summary"][n].get_mut("text") else {
                return Err(protocol());
            };
            text.push_str(delta);
            self.encoded_bytes += crate::media::json_size(delta)? - 2;
            self.bytes += delta.len();
            self.deltas += 1;
            self.first.get_or_insert(crate::now_ms());
            out.push(self.event(json!({"type":"response.reasoning_summary_text.delta","item_id":id,"output_index":i,"summary_index":n,"delta":delta})));
        }
        self.check_limits()
    }

    pub(super) fn consume_reasoning_delta(
        &mut self,
        p: &Value,
        out: &mut Vec<Value>,
    ) -> Result<()> {
        let id = p["itemId"].as_str().ok_or_else(protocol)?;
        if self.finished.contains(id) {
            return Err(protocol());
        }
        let i = self.reasoning(id, out)?;
        let n = p["summaryIndex"]
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(protocol)?;
        self.reasoning_delta(i, n, p["delta"].as_str().ok_or_else(protocol)?, out)?;
        Ok(())
    }

    pub(super) fn finish_reasoning(
        &mut self,
        raw: &Value,
        id: &str,
        out: &mut Vec<Value>,
    ) -> Result<()> {
        let i = self.reasoning(id, out)?;
        let mut item = json!({"type":"reasoning","id":id,"summary":raw["summary"]});
        if !item["summary"].is_array() {
            return Err(protocol());
        }
        if !raw["content"].is_null() {
            request::validate_reasoning_content(&raw["content"]).map_err(|_| protocol())?;
            item["content"] = raw["content"].clone();
            self.bytes += serde_json::to_vec(&raw["content"])?.len();
        }
        if self.items[i]["summary"].as_array().unwrap().len()
            > raw["summary"].as_array().unwrap().len()
        {
            return Err(protocol());
        }
        for (n, s) in raw["summary"].as_array().unwrap().iter().enumerate() {
            let text = s["text"].as_str().ok_or_else(protocol)?;
            let prior = self.items[i]["summary"][n]["text"].as_str().unwrap_or("");
            let suffix = text.strip_prefix(prior).ok_or_else(protocol)?.to_owned();
            self.reasoning_delta(i, n, &suffix, out)?;
            out.push(self.event(json!({"type":"response.reasoning_summary_text.done","item_id":id,"output_index":i,"summary_index":n,"text":text})));
            out.push(self.event(json!({"type":"response.reasoning_summary_part.done","item_id":id,"output_index":i,"summary_index":n,"part":s})));
        }
        opaque_fields(raw, &mut item);
        if !raw["encrypted_content"].is_null() {
            self.bytes += raw["encrypted_content"]
                .as_str()
                .ok_or_else(protocol)?
                .len();
        }
        out.push(
            self.event(json!({"type":"response.output_item.done","output_index":i,"item":item})),
        );
        self.items[i] = item;
        Ok(())
    }
}

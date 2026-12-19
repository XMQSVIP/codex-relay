use super::{Output, opaque_fields, protocol};
use crate::error::{Error, Result};
use serde_json::{Value, json};

fn part(text: &str) -> Value {
    json!({"type":"output_text","text":text,"annotations":[],"logprobs":[]})
}

impl Output {
    fn message(&mut self, id: &str, out: &mut Vec<Value>) -> Result<usize> {
        if let Some(i) = self.positions.get(id) {
            return Ok(*i);
        }
        let i = self.items.len();
        if i >= crate::media::HISTORY_COUNT {
            return Err(protocol());
        }
        self.positions.insert(id.into(), i);
        let item = json!({"id":id,"type":"message","role":"assistant","status":"in_progress","content":[]});
        out.push(
            self.event(json!({"type":"response.output_item.added","output_index":i,"item":item})),
        );
        out.push(self.event(json!({"type":"response.content_part.added","item_id":id,"output_index":i,"content_index":0,"part":part("")})));
        let mut item = item;
        item["content"] = json!([part("")]);
        self.encoded_bytes += crate::media::json_size(&item)? + usize::from(i != 0);
        self.items.push(item);
        Ok(i)
    }
    fn append(&mut self, index: usize, delta: &str, out: &mut Vec<Value>) -> Result<()> {
        if delta.is_empty() {
            return Ok(());
        }
        self.bytes += delta.len();
        if self.bytes > crate::media::BODY_LIMIT {
            return Err(Error::new(
                "UPSTREAM_INVALID_RESPONSE",
                "响应输出超过 32 MiB。",
            ));
        }
        let Some(Value::String(text)) = self.items[index]
            .get_mut("content")
            .and_then(|content| content.get_mut(0))
            .and_then(|part| part.get_mut("text"))
        else {
            return Err(protocol());
        };
        text.push_str(delta);
        self.encoded_bytes += crate::media::json_size(delta)? - 2; // existing quotes
        self.deltas += 1;
        self.first.get_or_insert(crate::now_ms());
        out.push(self.event(json!({"type":"response.output_text.delta","item_id":self.items[index]["id"],"output_index":index,"content_index":0,"delta":delta,"logprobs":[]})));
        Ok(())
    }

    pub(super) fn consume_message_delta(&mut self, p: &Value, out: &mut Vec<Value>) -> Result<()> {
        let id = p["itemId"].as_str().ok_or_else(protocol)?;
        if self.finished.contains(id) {
            return Err(protocol());
        }
        let i = self.message(id, out)?;
        self.append(i, p["delta"].as_str().ok_or_else(protocol)?, out)?;
        Ok(())
    }

    pub(super) fn finish_message(
        &mut self,
        raw: &Value,
        id: &str,
        out: &mut Vec<Value>,
    ) -> Result<()> {
        let content = raw["content"].as_array().ok_or_else(protocol)?;
        if !content
            .iter()
            .all(|v| v["type"] == "output_text" && v["text"].is_string())
        {
            return Err(protocol());
        }
        let text = content
            .iter()
            .map(|v| v["text"].as_str().unwrap())
            .collect::<String>();
        if self.json_object && !serde_json::from_str::<Value>(&text).is_ok_and(|v| v.is_object()) {
            return Err(Error::new(
                "UPSTREAM_INVALID_RESPONSE",
                "原生模型未返回有效 JSON 对象；json_object 校验失败。",
            ));
        }
        let i = self.message(id, out)?;
        let prior = self.items[i]["content"][0]["text"]
            .as_str()
            .ok_or_else(protocol)?;
        let suffix = text.strip_prefix(prior).ok_or_else(protocol)?.to_owned();
        self.append(i, &suffix, out)?;
        self.items[i]["status"] = json!(if raw["status"] == "incomplete" {
            "incomplete"
        } else {
            "completed"
        });
        opaque_fields(raw, &mut self.items[i]);
        if !raw["phase"].is_null() {
            self.items[i]["phase"] = raw["phase"].clone();
        }
        let annotations = content
            .iter()
            .filter_map(|v| v["annotations"].as_array())
            .flatten()
            .cloned()
            .collect::<Vec<_>>();
        self.items[i]["content"][0]["annotations"] = annotations.into();
        let part = self.items[i]["content"][0].clone();
        out.push(self.event(json!({"type":"response.output_text.done","item_id":id,"output_index":i,"content_index":0,"text":text,"logprobs":[]})));
        out.push(self.event(json!({"type":"response.content_part.done","item_id":id,"output_index":i,"content_index":0,"part":part})));
        out.push(self.event(
            json!({"type":"response.output_item.done","output_index":i,"item":self.items[i]}),
        ));
        Ok(())
    }
}

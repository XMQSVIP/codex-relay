//! Diagnostic only. Never use repetition to decide whether to deliver a chunk,
//! reset an idle deadline, or accept a tool call.
use serde_json::{Value, json};
use std::{
    collections::{HashSet, VecDeque},
    hash::{DefaultHasher, Hasher},
    time::Duration,
};
use tokio::time::Instant;
use uuid::Uuid;

const MAX_CALLS: usize = 16;
const MAX_WARNINGS: usize = 8;
const BLOCK: usize = 16;
const WINDOW: usize = 256;
const MIN_BLOCKS: usize = 64;
const MIN_DELTAS: u64 = 64;
const MIN_DURATION: Duration = Duration::from_secs(60);
const CHECK_INTERVAL: Duration = Duration::from_secs(5);
const MIN_REPEAT_PERCENT: usize = 85;

#[derive(Default)]
pub(super) struct Monitor {
    calls: Vec<Call>,
    warnings: usize,
}

struct Call {
    kind: &'static str,
    item: Option<Box<str>>,
    call_id: Option<Box<str>>,
    index: Option<u64>,
    started: Instant,
    next_check: Instant,
    bytes: u64,
    deltas: u64,
    blocks: VecDeque<Option<u64>>,
    partial: DefaultHasher,
    has_text: bool,
    warned: bool,
}

pub(super) struct Warning {
    kind: &'static str,
    duration: Duration,
    bytes: u64,
    deltas: u64,
    blocks: usize,
    repeated_percent: usize,
}

impl Warning {
    pub(super) fn record(&self, request_id: Uuid) -> Value {
        json!({
            "event":"official_tool_input_repetition", "requestId": request_id,
            "kind": self.kind, "durationMs": self.duration.as_millis(),
            "inputBytes": self.bytes, "deltaCount": self.deltas,
            "sampleBytes": self.blocks * BLOCK, "repeatedPercent": self.repeated_percent
        })
    }
}

impl Monitor {
    pub(super) fn observe(&mut self, kind: &str, event: &Value) -> Option<Warning> {
        let tool = match kind {
            "response.function_call_arguments.delta" => "function_call",
            "response.custom_tool_call_input.delta" => "custom_tool_call",
            "response.function_call_arguments.done"
            | "response.custom_tool_call_input.done"
            | "response.output_item.done" => {
                let completed = match kind {
                    "response.function_call_arguments.done" => "function_call",
                    "response.custom_tool_call_input.done" => "custom_tool_call",
                    _ => event["item"]["type"].as_str()?,
                };
                let item = event["item_id"]
                    .as_str()
                    .or_else(|| event["item"]["id"].as_str());
                let call_id = event["call_id"]
                    .as_str()
                    .or_else(|| event["item"]["call_id"].as_str());
                let index = event["output_index"].as_u64();
                self.calls
                    .retain(|c| c.kind != completed || !c.matches(item, call_id, index));
                return None;
            }
            "response.completed" | "response.incomplete" => {
                self.calls.clear();
                return None;
            }
            _ => return None,
        };
        if self.warnings >= MAX_WARNINGS {
            return None;
        }
        let delta = event["delta"].as_str().filter(|s| !s.is_empty())?;
        let item = event["item_id"].as_str();
        let call_id = event["call_id"].as_str();
        let index = event["output_index"].as_u64();
        // Never pool unidentifiable deltas across parallel calls.
        if [item, call_id]
            .into_iter()
            .flatten()
            .any(|id| id.is_empty() || id.len() > 512)
            || (item.is_none() && call_id.is_none() && index.is_none())
        {
            return None;
        }
        let now = Instant::now();
        let pos = self
            .calls
            .iter()
            .position(|c| c.kind == tool && c.matches(item, call_id, index));
        let call = if let Some(pos) = pos {
            let call = &mut self.calls[pos];
            if call.item.is_none() {
                call.item = item.map(Into::into);
            }
            if call.call_id.is_none() {
                call.call_id = call_id.map(Into::into);
            }
            call.index = call.index.or(index);
            call
        } else {
            if self.calls.len() >= MAX_CALLS {
                return None;
            }
            self.calls.push(Call {
                kind: tool,
                item: item.map(Into::into),
                call_id: call_id.map(Into::into),
                index,
                started: now,
                next_check: now + MIN_DURATION,
                bytes: 0,
                deltas: 0,
                blocks: VecDeque::new(),
                partial: DefaultHasher::new(),
                has_text: false,
                warned: false,
            });
            self.calls.last_mut()?
        };
        let warning = call.push(delta, now)?;
        self.warnings += 1;
        Some(warning)
    }
}

impl Call {
    fn matches(&self, item: Option<&str>, call_id: Option<&str>, index: Option<u64>) -> bool {
        // An identifier can be absent on either event. Require at least one
        // common identifier and reject any contradictory one.
        let item = self.item.as_deref().zip(item);
        let call = self.call_id.as_deref().zip(call_id);
        let index = self.index.zip(index);
        (item.is_some() || call.is_some() || index.is_some())
            && item.is_none_or(|(a, b)| a == b)
            && call.is_none_or(|(a, b)| a == b)
            && index.is_none_or(|(a, b)| a == b)
    }

    fn push(&mut self, delta: &str, now: Instant) -> Option<Warning> {
        if self.warned {
            return None;
        }
        self.deltas = self.deltas.saturating_add(1);
        // Block boundaries follow the UTF-8 byte stream, independent of how
        // the provider split it into events. Keep no copy of the argument.
        let mut bytes = delta.as_bytes();
        if bytes.len() >= (WINDOW + 1) * BLOCK {
            // A large fragment replaces the entire window. Skip directly to
            // the first complete block we will retain, even inside UTF-8.
            let tail = (self.bytes + bytes.len() as u64) % BLOCK as u64;
            let skip = bytes.len() - WINDOW * BLOCK - tail as usize;
            self.bytes += skip as u64;
            bytes = &bytes[skip..];
            self.partial = DefaultHasher::new();
            self.has_text = false;
        }
        for &byte in bytes {
            self.partial.write_u8(byte);
            self.has_text |= !byte.is_ascii_whitespace();
            self.bytes += 1;
            if self.bytes % BLOCK as u64 == 0 {
                if self.blocks.len() == WINDOW {
                    self.blocks.pop_front();
                }
                self.blocks
                    .push_back(self.has_text.then(|| self.partial.finish()));
                self.partial = DefaultHasher::new();
                self.has_text = false;
            }
        }
        if now < self.next_check || self.deltas < MIN_DELTAS || self.blocks.len() < MIN_BLOCKS {
            return None;
        }
        self.next_check = now + CHECK_INTERVAL;
        // Whitespace-only blocks stay in the denominator, never in the hits.
        let mut seen = HashSet::with_capacity(self.blocks.len());
        let repeats = self
            .blocks
            .iter()
            .flatten()
            .filter(|hash| !seen.insert(**hash))
            .count();
        let repeated_percent = 100 * repeats / self.blocks.len();
        if repeated_percent < MIN_REPEAT_PERCENT {
            return None;
        }
        self.warned = true;
        Some(Warning {
            kind: self.kind,
            duration: now - self.started,
            bytes: self.bytes,
            deltas: self.deltas,
            blocks: self.blocks.len(),
            repeated_percent,
        })
    }
}

#[cfg(test)]
mod tests;

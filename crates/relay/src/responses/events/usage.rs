//! Only the wire view changes. Output::usage always counts all native model steps.
use super::{Request, Usage};
use serde_json::{Value, json};

pub(super) enum ClientUsage {
    Cumulative,
    Model(Option<Usage>),
    Compacting {
        id: Option<String>,
        tokens: Option<u64>,
    },
    Compacted(Option<u64>),
}

impl ClientUsage {
    pub(super) fn new(request: &Request) -> Self {
        // Codex uses response.usage to decide whether to compact the next turn.
        if request
            .client_metadata
            .as_ref()
            .is_some_and(|m| m["request_kind"] == "turn")
        {
            Self::Model(None)
        } else {
            Self::Cumulative
        }
    }

    pub(super) fn model_step(&mut self, usage: Option<&Usage>) {
        // The compact request itself is billable, but its input is the old history.
        if matches!(self, Self::Model(_) | Self::Compacted(_)) {
            *self = Self::Model(usage.cloned());
        }
    }

    // collect rejects foreign threads and turns, but accepts some notifications
    // without a turn ID. Only use estimates scoped to the current turn.
    fn scoped(params: &Value) -> bool {
        params["turnId"].as_str().is_some_and(|id| !id.is_empty())
    }

    pub(super) fn compaction(&mut self, method: &str, params: &Value) {
        if matches!(self, Self::Cumulative) {
            return;
        }
        let item = params["item"]["id"]
            .as_str()
            .filter(|id| Self::scoped(params) && !id.is_empty() && id.len() <= 256);
        if method == "item/started" {
            let id = if matches!(self, Self::Compacting { .. }) {
                None
            } else {
                item.map(str::to_owned)
            };
            *self = Self::Compacting { id, tokens: None };
        } else {
            let snapshot = match self {
                Self::Compacting {
                    id: Some(id),
                    tokens,
                } if Some(id.as_str()) == item => *tokens,
                _ => None,
            };
            *self = Self::Compacted(snapshot);
        }
    }

    pub(super) fn snapshot(&mut self, params: &Value) {
        if let Self::Compacting { tokens, .. } = self {
            // Native reports a context estimate with no input/output breakdown.
            // Neither tokenUsage.total nor the compact call's raw usage is that estimate.
            let last = &params["tokenUsage"]["last"];
            if Self::scoped(params) && last["inputTokens"] == 0 && last["outputTokens"] == 0 {
                *tokens = last["totalTokens"]
                    .as_u64()
                    .filter(|n| (1..=i64::MAX as u64).contains(n));
            }
        }
    }

    pub(super) fn response(&self, total: Option<&Usage>, incomplete: bool) -> Value {
        if incomplete || matches!(self, Self::Cumulative) {
            return total.map_or(Value::Null, Usage::responses);
        }
        match self {
            Self::Model(Some(last)) => last.responses(),
            // After post-turn compaction the retained context is all input for
            // the next step. Keep this estimate out of accounting and cache stats.
            Self::Compacted(Some(n)) => {
                json!({"input_tokens":n,"output_tokens":0,"total_tokens":n})
            }
            _ => Value::Null,
        }
    }
}

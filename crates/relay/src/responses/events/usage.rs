//! Only the wire view changes. Output::usage always counts all native model steps.
use super::{Request, Usage};
use serde_json::Value;

pub(super) enum ClientUsage {
    Cumulative,
    Model(Option<Usage>),
    NativeOnly,
}

impl ClientUsage {
    pub(super) fn new(request: &Request) -> Self {
        if request.codex_turn() {
            Self::Model(None)
        } else {
            Self::Cumulative
        }
    }

    pub(super) fn model_step(&mut self, usage: Option<&Usage>) {
        if let Self::Model(last) = self {
            *last = usage.cloned();
        }
    }

    // The native checkpoint replaces history inside app-server only. Its new
    // usage (including the post-compact snapshot) cannot cover the original
    // transcript still held by Codex. With no provider count Codex keeps its
    // previous usage boundary and estimates the unreported tail itself.
    pub(super) fn native_compaction(&mut self) {
        if matches!(self, Self::Model(_)) {
            *self = Self::NativeOnly;
        }
    }

    pub(super) fn response(&self, total: Option<&Usage>, incomplete: bool) -> Value {
        let usage = match self {
            Self::Cumulative => total,
            _ if incomplete => total,
            Self::Model(last) => last.as_ref(),
            Self::NativeOnly => None,
        };
        usage.map_or(Value::Null, Usage::responses)
    }
}

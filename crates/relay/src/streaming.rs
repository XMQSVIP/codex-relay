//! Usage and execution summaries shared by native and direct upstream requests.
use crate::error::{Error, Result};
use serde::Serialize;
use serde_json::{Value, json};

/// Maximum time without write progress, independent of native cleanup deadlines.
pub(crate) const CLIENT_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

#[cfg(feature = "guard-diagnostics")]
mod guarded;
#[cfg(feature = "guard-diagnostics")]
pub use guarded::{
    GuardedSummary, StreamRequest, TextState, classify_failure, encode_sse, guarded_shared_stream,
    guarded_stream,
};

fn invalid() -> Error {
    Error::new("STREAM_PROTOCOL", "原生文本事件格式或顺序无效。")
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub cached_input_tokens: Option<u64>,
    pub reasoning_output_tokens: Option<u64>,
    pub cache_write_input_tokens: Option<u64>,
}
impl Usage {
    /// Add model steps within one turn, without inventing missing detail counts.
    pub(super) fn accumulate(&mut self, next: Self) -> Result<()> {
        let add = |a: u64, b: u64| {
            a.checked_add(b)
                .filter(|n| *n <= i64::MAX as u64)
                .ok_or_else(invalid)
        };
        let detail = |a: Option<u64>, b: Option<u64>| a.zip(b).map(|(a, b)| add(a, b)).transpose();
        *self = Self {
            input_tokens: add(self.input_tokens, next.input_tokens)?,
            output_tokens: add(self.output_tokens, next.output_tokens)?,
            total_tokens: add(self.total_tokens, next.total_tokens)?,
            cached_input_tokens: detail(self.cached_input_tokens, next.cached_input_tokens)?,
            reasoning_output_tokens: detail(
                self.reasoning_output_tokens,
                next.reasoning_output_tokens,
            )?,
            cache_write_input_tokens: detail(
                self.cache_write_input_tokens,
                next.cache_write_input_tokens,
            )?,
        };
        Ok(())
    }

    pub(crate) fn from_response(value: &Value) -> Result<Option<Self>> {
        if value.is_null() {
            return Ok(None);
        }
        Self::parse(&json!({
            "inputTokens":value["input_tokens"], "outputTokens":value["output_tokens"], "totalTokens":value["total_tokens"],
            "cachedInputTokens":value["input_tokens_details"]["cached_tokens"],
            "cacheWriteInputTokens":value["input_tokens_details"]["cache_write_tokens"],
            "reasoningOutputTokens":value["output_tokens_details"]["reasoning_tokens"]
        })).map(Some)
    }
    pub(crate) fn parse(value: &Value) -> Result<Self> {
        let count = |key: &str| {
            value[key]
                .as_u64()
                .filter(|n| *n <= i64::MAX as u64)
                .ok_or_else(invalid)
        };
        let optional = |key: &str| {
            if value.get(key).is_none_or(Value::is_null) {
                Ok(None)
            } else {
                count(key).map(Some)
            }
        };
        let result = Self {
            input_tokens: count("inputTokens")?,
            output_tokens: count("outputTokens")?,
            total_tokens: count("totalTokens")?,
            cached_input_tokens: optional("cachedInputTokens")?,
            reasoning_output_tokens: optional("reasoningOutputTokens")?,
            cache_write_input_tokens: optional("cacheWriteInputTokens")?,
        };
        if result.input_tokens.checked_add(result.output_tokens) != Some(result.total_tokens)
            || result
                .cached_input_tokens
                .is_some_and(|n| n > result.input_tokens)
            || result
                .cache_write_input_tokens
                .is_some_and(|n| n > result.input_tokens)
            || result
                .reasoning_output_tokens
                .is_some_and(|n| n > result.output_tokens)
        {
            return Err(invalid());
        }
        Ok(result)
    }
    pub(crate) fn responses(&self) -> Value {
        let mut value = json!({"input_tokens":self.input_tokens,"output_tokens":self.output_tokens,"total_tokens":self.total_tokens});
        if let Some(count) = self.cached_input_tokens {
            value["input_tokens_details"]["cached_tokens"] = json!(count);
        }
        if let Some(count) = self.cache_write_input_tokens {
            value["input_tokens_details"]["cache_write_tokens"] = json!(count);
        }
        if let Some(count) = self.reasoning_output_tokens {
            value["output_tokens_details"] = json!({"reasoning_tokens":count});
        }
        value
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamSummary {
    /// Submission to the model transport (native: app-server submission boundary).
    #[serde(skip)]
    pub model_started_at: Option<u64>,
    /// First observed model activity, which can precede deliverable output.
    #[serde(skip)]
    pub first_model_activity_at: Option<u64>,
    pub response_model: Option<String>,
    /// Actual tier explicitly reported by the upstream, never the requested tier.
    pub response_service_tier: Option<String>,
    pub thread_id: String,
    pub turn_id: String,
    pub item_ids: Vec<String>,
    pub outcome: String,
    pub native_status: Option<String>,
    pub error_code: Option<String>,
    /// Relay-generated diagnostic for delivery; never persist it with usage metadata.
    #[serde(skip)]
    pub error_message: Option<String>,
    /// A failed follow-up can retain both confirmed usage and upstream retry advice.
    #[serde(skip)]
    pub retry_after: Option<codex_http_client::RetryAfter>,
    pub delta_count: u32,
    pub text_bytes: usize,
    pub first_delta_at: Option<u64>,
    pub usage: Option<Usage>,
    pub interrupt_acknowledged: bool,
    pub cleanup_confirmed: bool,
}
impl StreamSummary {
    pub(crate) fn failure(&self) -> Error {
        let mut error = Error::new(
            self.error_code
                .as_deref()
                .unwrap_or("UPSTREAM_REQUEST_FAILED"),
            self.error_message.as_deref().unwrap_or("原生请求未完成。"),
        );
        error.retry_after = self.retry_after;
        error
    }

    pub(crate) fn model_first_response_ms(&self) -> Option<i64> {
        self.first_model_activity_at
            .or(self.first_delta_at)
            .zip(self.model_started_at)
            .and_then(|(first, started)| first.checked_sub(started))
            .map(|ms| ms.min(i64::MAX as u64) as i64)
    }
}
/// Keep only bounded model identifiers explicitly reported by the upstream.
pub(crate) fn reported_model(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|model| {
            !model.is_empty()
                && model.len() <= 256
                && model
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b))
        })
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn direct_summaries_do_not_emit_guard_diagnostics() {
        let summary = crate::upstream::summary(&json!({"model": "actual-model"}), None);
        let value = serde_json::to_value(summary).unwrap();
        assert_eq!(value["responseModel"], "actual-model");
        assert!(value.get("guard").is_none());
        assert!(value.get("firstModelActivityAt").is_none());
    }

    #[test]
    fn cache_writes_roundtrip_independently_of_cache_reads() {
        for details in [
            json!({"cached_tokens":742,"cache_write_tokens":51}),
            json!({"cache_write_tokens":0}),
            json!({"cached_tokens":0}),
            Value::Null,
        ] {
            let mut wire = json!({"input_tokens":1234,"output_tokens":18,"total_tokens":1252});
            if !details.is_null() {
                wire["input_tokens_details"] = details.clone();
            }
            let usage = Usage::from_response(&wire).unwrap().unwrap();
            assert_eq!(usage.cached_input_tokens, details["cached_tokens"].as_u64());
            assert_eq!(
                usage.cache_write_input_tokens,
                details["cache_write_tokens"].as_u64()
            );
            assert_eq!(usage.responses(), wire);
        }
    }

    #[test]
    fn model_step_usage_adds_all_details_and_checks_overflow_atomically() {
        let usage = Usage::parse(&json!({"inputTokens":10,"outputTokens":2,"totalTokens":12,
            "cachedInputTokens":4,"cacheWriteInputTokens":3,"reasoningOutputTokens":1}))
        .unwrap();
        let mut total = usage.clone();
        total.accumulate(usage.clone()).unwrap();
        assert_eq!(total.total_tokens, 24);
        assert_eq!(total.cache_write_input_tokens, Some(6));
        let unknown =
            Usage::parse(&json!({"inputTokens":1,"outputTokens":1,"totalTokens":2})).unwrap();
        total.accumulate(unknown).unwrap();
        assert_eq!(total.cached_input_tokens, None);
        assert_eq!(total.cache_write_input_tokens, None);
        assert_eq!(total.reasoning_output_tokens, None);
        let maximum =
            Usage::parse(&json!({"inputTokens":i64::MAX,"outputTokens":0,"totalTokens":i64::MAX}))
                .unwrap();
        let original = total.clone();
        assert!(total.accumulate(maximum).is_err());
        assert_eq!(total, original);
    }
}

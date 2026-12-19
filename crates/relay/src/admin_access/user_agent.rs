//! Incoming client User-Agent rules. Upstream headers are independent.
use crate::error::{Error, Result};
use regex::{RegexBuilder, RegexSet, RegexSetBuilder};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

const REGEX_LIMIT: usize = 2 * 1024 * 1024;

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Allowlist {
    regex: bool,
    rules: Vec<String>,
}

impl Allowlist {
    pub(super) fn compile(&self) -> Result<Option<Arc<RegexSet>>> {
        if self.rules.is_empty() {
            return Ok(None);
        }
        if self.rules.len() > 32 {
            return Err(Error::new("INVALID_INPUT", "最多可设置 32 条 UA 规则。"));
        }
        let mut patterns = Vec::with_capacity(self.rules.len());
        for (index, rule) in self.rules.iter().enumerate() {
            if rule.trim().is_empty() || rule.len() > 512 || rule.chars().any(char::is_control) {
                return Err(Error::new(
                    "INVALID_INPUT",
                    &format!(
                        "第 {} 条 UA 规则不能为空、包含控制字符或超过 512 字节。",
                        index + 1
                    ),
                ));
            }
            patterns.push(if self.regex {
                rule.clone()
            } else {
                format!(r"\A{}\z", regex::escape(rule))
            });
        }
        let set = RegexSetBuilder::new(&patterns)
            .size_limit(REGEX_LIMIT)
            .dfa_size_limit(REGEX_LIMIT)
            .build()
            .map_err(|_| {
                // Locate syntax errors only on a failed save, never per request.
                if let Some(index) = patterns.iter().position(|pattern| {
                    RegexBuilder::new(pattern)
                        .size_limit(REGEX_LIMIT)
                        .build()
                        .is_err()
                }) {
                    Error::new(
                        "INVALID_INPUT",
                        &format!(
                            "第 {} 条 UA 正则表达式无效或过于复杂，请检查后重试。",
                            index + 1
                        ),
                    )
                } else {
                    Error::new("INVALID_INPUT", "UA 规则整体过于复杂，请减少或简化规则。")
                }
            })?;
        Ok(Some(Arc::new(set)))
    }
}

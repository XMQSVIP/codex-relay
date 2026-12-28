//! Compare the actual web.run calls with this request, after restoring native
//! references. A completed tool call alone does not prove the right operation ran.
use super::Request;
use crate::error::{Error, Result};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, VecDeque};

fn invalid() -> Error {
    Error::new(
        "INVALID_INPUT",
        "搜索命令参数无效，请检查关键词、页面引用及查找文本。",
    )
}

fn canonical(commands: &Value) -> Result<Option<Map<String, Value>>> {
    let typed: codex_api::SearchCommands =
        serde::Deserialize::deserialize(commands).map_err(|_| invalid())?;
    let Value::Object(mut wire) = serde_json::to_value(typed)? else {
        return Err(invalid());
    };
    // The SDK omits optional nulls. Never discard an unknown non-null field.
    for (name, values) in commands.as_object().ok_or_else(invalid)? {
        if values.is_null() || values.as_array().is_some_and(Vec::is_empty) {
            continue;
        }
        let Some(encoded) = wire.get(name) else {
            return Ok(None);
        };
        if encoded == values {
            continue;
        }
        let actual = encoded.as_array().ok_or_else(invalid)?;
        for (item, encoded) in values.as_array().ok_or_else(invalid)?.iter().zip(actual) {
            if item
                .as_object()
                .ok_or_else(invalid)?
                .iter()
                .any(|(key, value)| !value.is_null() && encoded[key] != *value)
            {
                return Ok(None);
            }
        }
    }
    wire.retain(|_, v| !v.as_array().is_some_and(Vec::is_empty));
    Ok(Some(wire))
}

impl Request {
    /// Only unbound searches may choose a different transport. The model catalog
    /// used by the isolated app-server intentionally disables experimental tools.
    pub(in crate::profiles) fn direct_search_reason(
        &self,
        bound: bool,
    ) -> Result<Option<&'static str>> {
        let commands = &self.commands;
        if commands.is_null() {
            return Ok(None);
        }
        let Some(wire) = canonical(commands)? else {
            return Ok(Some("原生工具无法保留搜索命令扩展字段"));
        };
        let mut exact_url = false;
        let mut domains = false;
        for (name, items) in &wire {
            for item in items.as_array().into_iter().flatten() {
                if matches!(
                    name.as_str(),
                    "search_query" | "image_query" | "literature_search_query"
                ) {
                    if item["q"].as_str().is_none_or(|q| q.trim().is_empty()) {
                        return Err(invalid());
                    }
                    domains |= !item["domains"].is_null();
                }
                if name == "find" && item["pattern"].as_str().is_none_or(|v| v.trim().is_empty()) {
                    return Err(invalid());
                }
                if let Some(id) = item["ref_id"].as_str() {
                    if id.trim().is_empty() {
                        return Err(invalid());
                    }
                    if id.starts_with("https://") || id.starts_with("http://") {
                        if !url::Url::parse(id).is_ok_and(|u| u.has_host()) {
                            return Err(invalid());
                        }
                        exact_url = true;
                    } else if !bound {
                        return Err(super::expired());
                    }
                }
            }
        }
        Ok(if wire.get("literature_search_query").is_some() {
            Some("原生工具目录未启用 literature_search_query")
        } else if domains {
            Some("保留搜索命令的 domains 限制")
        } else if !bound && exact_url {
            Some("按完整网址直接执行搜索命令")
        } else {
            None
        })
    }
}

/// A model can split a batch. Each operation must consume exactly the next
/// requested item of its kind, including repeated items and optional controls.
#[derive(Default)]
pub(super) struct Expected {
    remaining: BTreeMap<String, VecDeque<Value>>,
    length: Option<Value>,
    mismatch: bool,
}

impl Expected {
    pub(super) fn new(commands: &Value) -> Option<Self> {
        if commands.is_null() {
            return None;
        }
        let Ok(Some(mut fields)) = canonical(commands) else {
            return Some(Self {
                mismatch: true,
                ..Default::default()
            });
        };
        let length = fields.remove("response_length");
        if fields.is_empty() {
            return None; // A context-only request leaves the choice to the model.
        }
        let remaining = fields
            .into_iter()
            .map(|(name, items)| {
                let Value::Array(items) = items else {
                    unreachable!()
                };
                (name, items.into())
            })
            .collect();
        Some(Self {
            remaining,
            length,
            mismatch: false,
        })
    }

    pub(super) fn observe(&mut self, arguments: &Value) {
        let Some(mut fields) = arguments
            .as_str()
            .and_then(crate::responses::native_tool_arguments)
            .and_then(|v| canonical(&v).ok().flatten())
        else {
            self.mismatch = true;
            return;
        };
        let length = fields.remove("response_length");
        self.mismatch |= fields.is_empty() || self.length != length;
        for (name, items) in &fields {
            for item in items.as_array().into_iter().flatten() {
                let expected = self.remaining.get_mut(name).and_then(VecDeque::pop_front);
                self.mismatch |= expected.as_ref() != Some(item);
            }
        }
    }

    pub(super) fn complete(&self) -> bool {
        !self.mismatch && self.remaining.values().all(VecDeque::is_empty)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn plan(commands: Value, bound: bool) -> Result<Option<&'static str>> {
        Request::search(&crate::search::SearchRequest {
            model: "m".into(),
            binding: "s".into(),
            body: json!({"id":"s","model":"m","commands":commands})
                .to_string()
                .into(),
        })
        .unwrap()
        .direct_search_reason(bound)
    }

    #[test]
    fn route_before_a_model_can_change_the_requested_operation() {
        for commands in [
            json!({"literature_search_query":[{"q":"papers"}]}),
            json!({"search_query":[{"q":"x","domains":["example.org"]}]}),
            json!({"search_query":[{"q":"x","extension":true}]}),
            json!({"future_operation":[{"test":true}]}),
        ] {
            for bound in [false, true] {
                assert!(plan(commands.clone(), bound).unwrap().is_some());
            }
        }
        for commands in [
            json!({"open":[{"ref_id":"https://example.org"}]}),
            json!({"find":[{"ref_id":"http://example.org","pattern":"q"}]}),
        ] {
            assert!(plan(commands.clone(), false).unwrap().is_some());
            assert!(plan(commands, true).unwrap().is_none());
        }
        assert!(plan(json!({"open":[{"ref_id":"turn0search0"}]}), false).is_err());
        assert!(
            plan(json!({"open":[{"ref_id":"turn0search0"}]}), true)
                .unwrap()
                .is_none()
        );
        for bad in [
            json!({"open":[{"ref_id":"https://"}]}),
            json!({"find":[{"ref_id":"https://example.org"}]}),
            json!({"search_query":[{"q":" "}]}),
        ] {
            assert_eq!(plan(bad, false).unwrap_err().code, "INVALID_INPUT");
        }
    }

    #[test]
    fn split_batches_preserve_counts_order_and_parameters() {
        let query =
            json!({"search_query":[{"q":"a","recency":5},{"q":"b"}],"response_length":"short"});
        let first = json!({"search_query":[{"q":"a","recency":5,"domains":null}],"response_length":"short"});
        let last = json!({"search_query":[{"q":"b"}],"open":[],"response_length":"short"});
        for (calls, valid) in [
            (vec![query.clone()], true),
            (vec![first.clone(), last.clone()], true),
            (vec![first.clone()], false),
            (vec![last.clone(), first.clone()], false),
            (vec![first, last.clone(), last], false),
        ] {
            let mut check = Expected::new(&query).unwrap();
            for call in calls {
                check.observe(&Value::String(call.to_string()));
            }
            assert_eq!(check.complete(), valid);
        }
    }

    #[test]
    fn rewritten_or_ambiguous_arguments_are_never_successful() {
        let requested = json!({"find":[{"ref_id":"turn0view1","pattern":"needle"}]});
        for text in [
            r#"{"find":[{"ref_id":"turn0view2","pattern":"needle"}]}"#,
            r#"{"find":[{"ref_id":"turn0view1","pattern":"other"}]}"#,
            r#"{"find":[{"ref_id":"turn0view1","pattern":"other","pattern":"needle"}]}"#,
            r#"{"search_query":[{"q":"needle"}]}"#,
            r#"{"find":[{"ref_id":"turn0view1","pattern":"needle"}],"open":[{"ref_id":"turn0view2"}]}"#,
            "not JSON",
        ] {
            let mut check = Expected::new(&requested).unwrap();
            check.observe(&json!(text));
            assert!(!check.complete());
        }
    }
}

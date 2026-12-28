//! A replacement app-server can issue turn0search0 again. Scope its references
//! to this live worker, so a late follow-up cannot open the wrong result.
use super::{Request, expired, request};
use crate::error::Result;
use regex::Regex;
use serde_json::Value;
use std::{borrow::Cow, sync::LazyLock};

// Leave source URLs intact, including paths that look like citations.
static OUTPUT_PART: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i:https?)://[^\s<>]+|\bturn[0-9]+[a-zA-Z]+[0-9]+\b").unwrap());

fn url(value: &str) -> bool {
    value.starts_with("https://") || value.starts_with("http://")
}

fn contains_reference(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(contains_reference),
        Value::Object(fields) => fields.iter().any(|(key, v)| {
            if key == "ref_id" {
                !v.as_str().is_some_and(url)
            } else {
                contains_reference(v)
            }
        }),
        _ => false,
    }
}

// Only explicit, self-contained commands can restart an expired binding.
// Empty options do not turn a context-only follow-up into a new search.
fn independent(commands: &Value, context: &Value) -> bool {
    if !(context.is_null()
        || context.as_array().is_some_and(Vec::is_empty)
        || context.as_str().is_some_and(|s| s.trim().is_empty()))
    {
        return false;
    }
    let Some(fields) = commands.as_object() else {
        return false;
    };
    let mut found = false;
    for (name, value) in fields {
        if value.is_null() || value.as_array().is_some_and(Vec::is_empty) {
            continue;
        }
        if name == "response_length" && value.is_string() {
            continue;
        }
        let Some(items) = value.as_array() else {
            return false;
        };
        for item in items {
            let valid = match name.as_str() {
                "search_query" | "image_query" => {
                    item["q"].as_str().is_some_and(|q| !q.trim().is_empty())
                }
                "open" | "find" => item["ref_id"].as_str().is_some_and(url),
                _ => false,
            };
            if !valid {
                return false;
            }
            found = true;
        }
    }
    found
}

#[derive(Clone)]
pub(super) struct References(Option<String>);

impl References {
    pub(super) fn start(req: &Request, bound: bool) -> Result<Self> {
        if contains_reference(&req.commands) || (bound && !independent(&req.commands, &req.context))
        {
            return Err(expired());
        }
        // Preserve the turn<digits>search<digits> form recognized by Desktop.
        Ok(Self(bound.then(|| {
            format!(
                "turn{}",
                1_000_000_000 + uuid::Uuid::new_v4().as_u128() % 9_000_000_000
            )
        })))
    }

    pub(super) fn input<'a>(&self, req: &'a Request) -> Result<Cow<'a, [Value]>> {
        let Some(prefix) = &self.0 else {
            return Ok(Cow::Borrowed(&req.input));
        };
        if !contains_reference(&req.commands) {
            return Ok(Cow::Borrowed(&req.input));
        }
        let mut commands = req.commands.clone();
        restore(&mut commands, prefix)?;
        Ok(Cow::Owned(request::search_input(&commands, &req.context)))
    }

    pub(super) fn expose(&self, response: &mut Value) {
        let Some(prefix) = &self.0 else { return };
        if let Some(text) = response["output"].as_str() {
            let scoped = OUTPUT_PART.replace_all(text, |m: &regex::Captures<'_>| {
                match m[0].strip_prefix("turn") {
                    Some(suffix) => format!("{prefix}{suffix}"),
                    None => m[0].to_owned(),
                }
            });
            if let Cow::Owned(scoped) = scoped {
                response["output"] = Value::String(scoped);
            }
        }
        if let Some(results) = response["results"].as_array_mut() {
            for result in results {
                if let Some(id) = result["ref_id"]
                    .as_str()
                    .and_then(|s| s.strip_prefix("turn"))
                {
                    result["ref_id"] = Value::String(format!("{prefix}{id}"));
                }
            }
        }
    }
}

fn restore(value: &mut Value, prefix: &str) -> Result<()> {
    match value {
        Value::Array(items) => {
            for item in items {
                restore(item, prefix)?;
            }
        }
        Value::Object(fields) => {
            for (key, field) in fields {
                if key == "ref_id" {
                    let id = field.as_str().ok_or_else(expired)?;
                    if !url(id) {
                        let suffix = id
                            .strip_prefix(prefix)
                            .filter(|s| !s.is_empty())
                            .ok_or_else(expired)?;
                        *field = Value::String(format!("turn{suffix}"));
                    }
                } else {
                    restore(field, prefix)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn search(commands: Value, input: Value) -> Request {
        Request::search(&crate::search::SearchRequest {
            model: "m".into(),
            binding: "fixture".into(),
            body: json!({"model":"m", "id":"id", "commands":commands, "input":input})
                .to_string()
                .into(),
        })
        .unwrap()
    }

    #[test]
    fn a_lost_binding_accepts_only_independent_searches() {
        let query = json!({"search_query":[{"q":"news"}]});
        for commands in [
            query.clone(),
            json!({"image_query":[{"q":"art"}],"open":[]}),
            json!({"open":[{"ref_id":"https://example.test/"}]}),
            json!({"find":[{"ref_id":"http://example.test/","pattern":"test"}]}),
        ] {
            for context in [Value::Null, json!([]), json!("")] {
                assert!(References::start(&search(commands.clone(), context), true).is_ok());
            }
        }
        for commands in [
            json!({}),
            json!({"search_query":[]}),
            json!({"search_query":[{"q":" "}]}),
            json!({"other":[{"q":"test"}]}),
            json!({"search_query":[{"q":"x"}], "open":[{"ref_id":"turn0search0"}]}),
            json!({"click":[{"ref_id":"turn0view0", "id":1}]}),
            json!({"screenshot":[{"ref_id":"turn0view0","pageno":0}]}),
        ] {
            assert!(References::start(&search(commands, Value::Null), true).is_err());
        }
        let with_history = search(query, json!([{"type":"message"}]));
        assert!(References::start(&with_history, true).is_err());
        assert!(References::start(&with_history, false).is_ok());
    }

    #[test]
    fn references_are_bound_to_a_single_recovered_worker() {
        let query = search(json!({"search_query":[{"q":"news"}]}), Value::Null);
        let first = References::start(&query, false).unwrap();
        let recovered = References::start(&query, true).unwrap();
        let later = References::start(&query, true).unwrap();
        let original = json!({"output":"turn0search0 turn1view2 https://example.test/turn0search0", "results":[
            {"ref_id":"turn0search0", "url":"https://example.test/", "title":"text"},
            {"ref_id":"turn1view2"}]});
        let mut result = original.clone();
        first.expose(&mut result);
        assert_eq!(result, original);
        recovered.expose(&mut result);
        let ids = &result["results"];
        let current = ids[0]["ref_id"].as_str().unwrap();
        assert_ne!(current, "turn0search0");
        assert_eq!(
            result["output"],
            format!(
                "{current} {} https://example.test/turn0search0",
                ids[1]["ref_id"].as_str().unwrap()
            )
        );
        assert_eq!(ids[0]["url"], original["results"][0]["url"]);
        let open = |id: &str| search(json!({"open":[{"ref_id":id}]}), Value::Null);
        assert!(References::start(&open("turn0search0"), false).is_err());
        assert!(recovered.input(&open("turn0search0")).is_err());
        assert!(later.input(&open(current)).is_err());
        assert_eq!(
            &*recovered.input(&open(current)).unwrap(),
            open("turn0search0").input
        );
        let mixed = search(
            json!({"find":[{"ref_id":current}],"open":[{"ref_id":"turn1view2"}]}),
            Value::Null,
        );
        assert!(recovered.input(&mixed).is_err());
    }
}

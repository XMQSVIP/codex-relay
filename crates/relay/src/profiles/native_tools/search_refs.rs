//! A new native search thread can issue turn0search0 again, even in the same
//! process. Scope its references so a late follow-up cannot open the wrong result.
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

// Desktop includes recent messages even for a new query in the same chat.
// Keep that input intact, but don't resume tool history on a replacement thread.
fn conversation_context(context: &Value) -> bool {
    match context {
        Value::Null | Value::String(_) => true,
        Value::Array(items) => items.iter().all(|item| {
            let message = item["type"] == "message"
                || (item.get("type").is_none()
                    && matches!(item["role"].as_str(), Some("user" | "assistant")));
            message && !contains_reference(item)
        }),
        _ => false,
    }
}

// Only explicit, self-contained commands can start a replacement thread.
fn independent(commands: &Value, context: &Value) -> bool {
    if !conversation_context(context) {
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
                "open" | "find" => item["ref_id"].as_str().is_some_and(|id| {
                    url(id) && url::Url::parse(id).is_ok_and(|address| address.has_host())
                }),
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

    pub(super) fn prepare<'a>(
        &self,
        req: &'a Request,
    ) -> Result<(Cow<'a, [Value]>, Cow<'a, Value>)> {
        if !contains_reference(&req.commands) {
            return Ok((Cow::Borrowed(&req.input), Cow::Borrowed(&req.commands)));
        }
        let mut commands = req.commands.clone();
        restore(&mut commands, self.0.as_deref())?;
        let input = request::search_input(&commands, &req.context);
        Ok((Cow::Owned(input), Cow::Owned(commands)))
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

fn restore(value: &mut Value, prefix: Option<&str>) -> Result<()> {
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
                    if url(id) {
                        continue;
                    }
                    if let Some(prefix) = prefix {
                        let suffix = id
                            .strip_prefix(prefix)
                            .filter(|s| s.as_bytes().first().is_some_and(u8::is_ascii_digit))
                            .ok_or_else(expired)?;
                        *field = Value::String(format!("turn{suffix}"));
                    } else if id.strip_prefix("turn").is_some_and(|s| {
                        s.as_bytes()
                            .get(..11)
                            .is_some_and(|digits| digits.iter().all(u8::is_ascii_digit))
                    }) {
                        // A ten-digit scope followed by a native turn number is
                        // reserved for sibling/replacement threads.
                        return Err(expired());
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
    use super::super::{Session, ThreadPlan};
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
        let history = json!([
            {"type":"message","role":"user","content":[{"type":"input_text","text":"news"}]},
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"see turn0search0"}]},
            {"role":"user","content":"latest updates"}
        ]);
        for commands in [
            json!({"search_query":[{"q":"news"}],"response_length":"short"}),
            json!({"image_query":[{"q":"art"}],"open":[]}),
            json!({"open":[{"ref_id":"https://example.test/"}]}),
            json!({"find":[{"ref_id":"http://example.test/","pattern":"test"}]}),
        ] {
            for context in [
                Value::Null,
                json!([]),
                json!(""),
                json!("news"),
                history.clone(),
            ] {
                let request = search(commands.clone(), context.clone());
                let recovered = References::start(&request, true).unwrap();
                assert_eq!(
                    &*recovered.prepare(&request).unwrap().0,
                    request::search_input(&commands, &context)
                );
            }
        }
        for commands in [
            Value::Null,
            json!({}),
            json!({"response_length":"short"}),
            json!({"search_query":[]}),
            json!({"search_query":[{"q":" "}]}),
            json!({"other":[{"q":"test"}]}),
            json!({"open":[{"ref_id":"https://"}]}),
            json!({"find":[{"ref_id":"turn0search0","pattern":"test"}]}),
            json!({"search_query":[{"q":"x"}], "open":[{"ref_id":"turn0search0"}]}),
            json!({"click":[{"ref_id":"turn0view0", "id":1}]}),
            json!({"screenshot":[{"ref_id":"turn0view0","pageno":0}]}),
        ] {
            for context in [Value::Null, history.clone()] {
                assert!(References::start(&search(commands.clone(), context), true).is_err());
            }
        }
    }

    #[test]
    fn a_new_query_cannot_recover_prior_tool_state() {
        for context in [
            json!([{"type":"web_search_call","status":"completed"}]),
            json!([{"type":"function_call_output","call_id":"old"}]),
            json!([{"type":"message","role":"assistant","content":[{"ref_id":"turn0view0"}]}]),
            json!([{"encrypted_content":"opaque"}]),
        ] {
            let request = search(json!({"search_query":[{"q":"news"}]}), context);
            assert!(References::start(&request, true).is_err());
            assert!(References::start(&request, false).is_ok());
        }
    }

    #[test]
    fn sliding_context_rotates_only_for_independent_commands() {
        let a = json!({"role":"user","content":"first"});
        let b = json!({"role":"user","content":"second"});
        let c = json!({"role":"user","content":"third"});
        let session = Session {
            thread: "active".into(),
            context: json!([a, b]),
            references: References(None),
        };
        let plan_for = |req: &Request| Session::select(std::slice::from_ref(&session), req);
        let query = json!({"search_query":[{"q":"update"}]});
        let follow = json!({"open":[{"ref_id":"turn0search0"}]});
        for commands in [
            json!({}),
            follow.clone(),
            json!({"search_query":[{"q":"update"}], "open":follow["open"]}),
        ] {
            assert!(plan_for(&search(commands, json!([b, c]))).is_err());
        }
        assert!(plan_for(&search(query.clone(), json!([a, c]))).is_err());
        for context in [json!([a, b]), json!([a, b, c])] {
            let (plan, refs) = plan_for(&search(follow.clone(), context)).unwrap();
            assert!(matches!(plan, ThreadPlan::Continue(id) if id == "active"));
            assert!(refs.0.is_none());
        }
        for commands in [query, json!({"open":[{"ref_id":"https://example.test/"}]})] {
            let (plan, refs) = plan_for(&search(commands, json!([b, c]))).unwrap();
            assert!(matches!(plan, ThreadPlan::Replace(id) if id == "active"));
            assert!(
                refs.prepare(&search(follow.clone(), json!([b, c])))
                    .is_err()
            );
        }
    }

    #[test]
    fn disjoint_windows_are_bounded_and_never_share_references() {
        let window =
            |a: &str, b: &str| json!([{"role":"user","content":a},{"role":"user","content":b}]);
        let first = window("a", "b");
        let second = window("c", "d");
        let mut sessions = vec![Session {
            thread: "one".into(),
            context: first.clone(),
            references: References(None),
        }];
        let query = |context: Value| search(json!({"search_query":[{"q":"new"}]}), context);
        let open = |id: &str, context: Value| search(json!({"open":[{"ref_id":id}]}), context);
        assert!(Session::select(&sessions, &open("turn0search0", second.clone())).is_err());
        let (plan, refs) = Session::select(&sessions, &query(second.clone())).unwrap();
        assert!(matches!(plan, ThreadPlan::Start));
        let mut result = json!({"output":"turn0search0"});
        refs.expose(&mut result);
        let id = result["output"].as_str().unwrap();
        sessions.push(Session {
            thread: "two".into(),
            context: second.clone(),
            references: refs,
        });
        assert!(Session::select(&sessions, &query(window("e", "f"))).is_err());
        for (context, own, other, thread) in [
            (first, "turn0search0", id, "one"),
            (second, id, "turn0search0", "two"),
        ] {
            let valid = open(own, context.clone());
            let (plan, refs) = Session::select(&sessions, &valid).unwrap();
            assert!(matches!(plan,ThreadPlan::Continue(t) if t==thread));
            let (_, restored) = refs.prepare(&valid).unwrap();
            assert_eq!(restored["open"][0]["ref_id"], "turn0search0");
            assert!(refs.prepare(&open(other, context)).is_err());
        }
    }

    #[test]
    fn references_are_bound_to_a_single_recovered_thread() {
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
        assert!(recovered.prepare(&open("turn0search0")).is_err());
        assert!(later.prepare(&open(current)).is_err());
        assert_eq!(
            &*recovered.prepare(&open(current)).unwrap().0,
            open("turn0search0").input
        );
        let mixed = search(
            json!({"find":[{"ref_id":current}],"open":[{"ref_id":"turn1view2"}]}),
            Value::Null,
        );
        assert!(recovered.prepare(&mixed).is_err());
    }
}

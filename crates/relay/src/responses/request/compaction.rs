//! Reproduce the isolated app-server prefix only after matching the entire
//! idle transcript. Never rewrite the history used for authorization or reuse.
use super::Request;
use serde_json::{Value, json};
use std::borrow::Cow;

impl Request {
    pub(crate) fn matched_compaction_input<'a>(
        &self,
        history: &'a [Value],
        options: &mut Value,
        lite: bool,
    ) -> Option<Vec<Cow<'a, Value>>> {
        if !self.isolated_tools() || !self.omitted.is_empty() || self.json_object() {
            return None;
        }
        // Dynamic, deferred and hosted tools don't have a single fixed catalog.
        // Leave unsupported histories intact, including legacy typed IDs.
        for item in history {
            if item.get("encrypted_function_args").is_some()
                || (item.get("encrypted_content").is_some()
                    && !matches!(
                        item["type"].as_str(),
                        Some("reasoning" | "compaction" | "context_compaction")
                    ))
            {
                return None;
            }
            match item["type"].as_str()? {
                "function_call" | "custom_tool_call" => {
                    let ns = item["namespace"].as_str();
                    let name = item["name"].as_str()?;
                    if !self.has_scoped_tool(ns, name)
                        || self.is_custom_tool(ns, name) != (item["type"] == "custom_tool_call")
                    {
                        return None;
                    }
                }
                "additional_tools"
                    if self.repeated_catalog(item)
                        && item
                            .as_object()?
                            .keys()
                            .all(|k| matches!(k.as_str(), "id" | "type" | "role" | "tools")) => {}
                "message"
                | "reasoning"
                | "compaction"
                | "context_compaction"
                | "configuration_update"
                | "function_call_output"
                | "custom_tool_call_output"
                | "agent_message"
                | "compaction_trigger" => {}
                _ => return None,
            }
        }
        let mut input = Vec::with_capacity(history.len() + 3);
        if !self.tools.is_empty() {
            // Use the exact same registration as thread/start, including aliases,
            // namespace descriptions and the custom-tool wrapper schema.
            let mut functions = crate::protocol_tools::from_native(&self.dynamic_tools()).ok()?;
            for function in &mut functions {
                function.as_object_mut()?.remove("defer_loading");
            }
            if lite {
                let mut catalog = json!({"type":"additional_tools", "role":"developer",
                    "tools":[{"type":"namespace","name":"functions","description":"","tools":functions}]});
                if let Some(first) = history
                    .first()
                    .filter(|i| i["type"] == "additional_tools" && i["id"].is_string())
                {
                    catalog["id"] = first["id"].clone();
                }
                input.push(Cow::Owned(catalog));
            } else {
                options["tools"] = Value::Array(functions);
            }
        }
        if lite {
            options.as_object_mut()?.remove("tools");
            options["parallel_tool_calls"] = json!(false);
        }
        let developer = self.developer_instructions(lite);
        options.as_object_mut()?.remove("instructions");
        if !developer.is_empty() {
            input.push(Cow::Owned(json!({"type":"message","role":"developer",
                "content":[{"type":"input_text","text":developer}]})));
        }
        // native_input removes the trigger and redundant catalog copies, and
        // maps calls and paired results using the same identifiers as generation.
        let mut projected = self.native_input(history, None);
        for item in &mut projected {
            if item["type"] == "message" && item["role"] == "assistant" {
                strip_display_defaults(item);
            }
        }
        input.extend(projected);
        input.push(Cow::Owned(json!({"type":"compaction_trigger"})));
        Some(input)
    }
}

fn strip_display_defaults(item: &mut Cow<'_, Value>) {
    let empty_logprobs = |p: &Value| {
        p["type"] == "output_text" && p["logprobs"].as_array().is_some_and(Vec::is_empty)
    };
    if item["status"] == "completed" {
        item.to_mut().as_object_mut().unwrap().remove("status");
    }
    if item["content"]
        .as_array()
        .is_some_and(|parts| parts.iter().any(empty_logprobs))
    {
        for part in item.to_mut()["content"].as_array_mut().unwrap() {
            if empty_logprobs(part) {
                part.as_object_mut().unwrap().remove("logprobs");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(body: Value) -> (Request, Vec<Value>, Value) {
        let mut request = Request::parse(body).unwrap();
        let mut history = std::mem::take(&mut request.input);
        super::super::validate_history(&history).unwrap();
        request.resolve_client_history(&mut history).unwrap();
        let options = request.compaction_body.take().unwrap();
        (request, history, options)
    }

    #[test]
    fn lite_prefix_uses_registered_tools_and_preserves_the_client_ledger() {
        let catalog = json!({"type":"additional_tools","role":"developer","tools":[
            {"type":"namespace","name":"functions","description":"","tools":[
                {"type":"custom","name":"exec","description":"Run","format":{"type":"text"}}]},
            {"type":"namespace","name":"other","description":"Other","tools":[
                {"type":"function","name":"echo","parameters":{"type":"object"}}]}
        ]});
        let (r, history, mut options) = resolve(
            json!({"model":"m","instructions":"Guide","input":[
            catalog,{"role":"user","content":"run"},
            {"type":"custom_tool_call","namespace":"functions","name":"exec","call_id":"c","id":"ctc_test","input":"hello"},
            {"type":"custom_tool_call_output","call_id":"c","id":"ctco_test","output":"done"},
            catalog,
            {"type":"function_call","namespace":"other","name":"echo","call_id":"f","arguments":"{}"},
            {"type":"function_call_output","call_id":"f","output":"ok"},
            {"role":"assistant","status":"completed","phase":"final_answer","internal_chat_message_metadata_passthrough":"opaque",
             "content":[{"type":"output_text","text":"done","logprobs":[],"annotations":[]}]},
            {"type":"compaction_trigger"}]}),
        );
        let input = r
            .matched_compaction_input(&history, &mut options, true)
            .unwrap();
        assert_eq!(input.len(), 9);
        assert_eq!(input[0]["tools"][0]["name"], "functions");
        let members = &input[0]["tools"][0]["tools"];
        assert_eq!(members[0]["type"], "function");
        assert_eq!(members[0]["name"], input[3]["name"]);
        assert_eq!(members[1]["name"], "other__echo");
        assert_eq!(members[1]["name"], input[5]["name"]);
        assert_eq!(input[1]["content"][0]["text"], "Guide");
        assert_eq!(input[3]["type"], "function_call");
        assert_eq!(input[3]["arguments"], json!({"input":"hello"}).to_string());
        assert_eq!(input[4]["type"], "function_call_output");
        for item in &input[3..5] {
            assert!(item.get("id").is_none());
            assert_eq!(item["call_id"], "c");
        }
        assert!(input[7].get("status").is_none());
        assert!(input[7]["content"][0].get("logprobs").is_none());
        assert_eq!(input[7]["phase"], "final_answer");
        assert_eq!(
            input[7]["internal_chat_message_metadata_passthrough"],
            "opaque"
        );
        assert_eq!(input[8]["type"], "compaction_trigger");
        assert_eq!(options["parallel_tool_calls"], false);
        assert!(options.get("tools").is_none() && options.get("instructions").is_none());
        assert_eq!(history[2]["id"], "ctc_test");
        assert_eq!(history[7]["status"], "completed");
    }

    #[test]
    fn non_lite_keeps_top_level_tools_and_ciphertext_or_falls_back_as_a_unit() {
        let (r, mut history, mut options) = resolve(json!({"model":"m","instructions":"Guide",
            "tools":[{"type":"custom","name":"exec","description":"Run","format":{"type":"text"}}],
            "input":[{"type":"compaction","encrypted_content":"opaque"},
                {"type":"custom_tool_call","name":"exec","call_id":"c","input":"hello"},
                {"type":"custom_tool_call_output","call_id":"c","output":"done"},
                {"type":"compaction_trigger"}]}));
        let mut projected = options.clone();
        let input = r
            .matched_compaction_input(&history, &mut projected, false)
            .unwrap();
        assert_eq!(projected["tools"][0]["type"], "function");
        assert_eq!(projected["tools"][0]["name"], input[2]["name"]);
        assert_eq!(input[1].as_ref(), &history[0]);
        assert!(!input.iter().any(|v| v["type"] == "additional_tools"));
        let original = options.clone();
        history[1]["encrypted_function_args"] = json!("sealed");
        assert!(
            r.matched_compaction_input(&history, &mut options, false)
                .is_none()
        );
        assert_eq!(options, original);
    }

    #[test]
    fn dynamic_catalog_falls_back_without_partial_rewrites() {
        let (r, history, mut options) = resolve(json!({"model":"m","instructions":"Guide",
            "tools":[{"type":"function","name":"later","parameters":{"type":"object"},"defer_loading":true}],
            "input":[{"role":"user","content":"hi"},{"type":"compaction_trigger"}]}));
        let original = options.clone();
        assert!(
            r.matched_compaction_input(&history, &mut options, true)
                .is_none()
        );
        assert_eq!(options, original);
    }

    #[test]
    fn compaction_resolves_missing_effort_after_history_updates() {
        for (reasoning, expected) in [
            (json!({}), "high"),
            (json!({"effort":"none"}), "low"),
            (json!({"effort":"medium","context":"all_turns"}), "medium"),
        ] {
            let (_, _, options) = resolve(json!({"model":"m","reasoning":reasoning,"input":[
                {"type":"configuration_update","reasoning":{"effort":"high"}},
                {"role":"user","content":"hi"},{"type":"compaction_trigger"}]}));
            assert_eq!(options["reasoning"]["effort"], expected);
        }
    }
}

//! Reproduce the isolated app-server prefix only after matching the entire
//! idle or pending-tool transcript. Never rewrite the history used for authorization or reuse.
use super::Request;
use codex_protocol::DEFAULT_FUNCTION_NAMESPACE;
use serde_json::{Value, json};
use std::borrow::Cow;

pub(crate) struct CompactionProjection<'a> {
    pub input: Vec<Cow<'a, Value>>,
    pub live_start: usize,
    pub filtered_updates: usize,
}

impl Request {
    pub(crate) fn matched_compaction_input<'a>(
        &self,
        history: &'a [Value],
        options: &mut Value,
        lite: bool,
        injected_items: usize,
    ) -> Option<Vec<Cow<'a, Value>>> {
        // Standalone and cold rebuilds have no live RPC observations.
        let CompactionProjection {
            mut input,
            live_start,
            ..
        } = self.compaction_projection(history, options, lite, injected_items, None)?;
        for item in &mut input[live_start..] {
            if item["type"] == "message" && item["role"] == "assistant" {
                strip_display_defaults(item);
            } else if lite && item["type"] == "function_call" && item["namespace"].is_null() {
                item.to_mut()["namespace"] = json!(DEFAULT_FUNCTION_NAMESPACE);
            }
        }
        Some(input)
    }

    /// Return the first live index after hoisting tools and adding instructions.
    /// Native output defaults are resolved once, from the verified RPC item.
    pub(crate) fn compaction_projection<'a>(
        &self,
        history: &'a [Value],
        options: &mut Value,
        lite: bool,
        injected_items: usize,
        injected_effort: Option<&str>,
    ) -> Option<CompactionProjection<'a>> {
        if !self.isolated_tools() || !self.omitted.is_empty() || self.json_object() {
            return None;
        }
        // Dynamic, deferred and hosted tools don't have a single fixed catalog.
        // Leave unsupported histories intact.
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
                "additional_tools" if self.repeated_catalog(item) => {}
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
        // Validate the boundary before changing any options. A rebuilt thread
        // received the original prefix via inject_items, not via live callbacks.
        let mut projected = self.native_input(history, None);
        let (injected, live) = projected.split_at_mut_checked(injected_items)?;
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
                    "tools":[{"type":"namespace","name":DEFAULT_FUNCTION_NAMESPACE,"description":"","tools":functions}]});
                // A partial batch ID cannot identify the rebuilt full catalog.
                if let Some(first) = history.first().filter(|i| {
                    i["type"] == "additional_tools"
                        && i["id"].is_string()
                        && i["tools"].as_array().map(Vec::as_slice) == Some(self.declared_tools())
                }) {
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
        // app-server omits configuration_update from thread/inject_items because
        // it lacks harness provenance. The first turn pins the baseline. Keep
        // later, live updates and never change the effective effort of the turn.
        let is_update = |item: &Cow<'_, Value>| item["type"] == "configuration_update";
        let live_update = live.iter().rev().find(|item| is_update(item));
        let baseline = injected_effort.filter(|&effort| {
            self.reasoning_context_all_turns
                && (injected.iter().any(is_update) || (lite && live_update.is_some()))
                && self.reasoning["effort"]
                    .as_str()
                    .is_some_and(super::standard_effort)
                && live_update.map_or(Some(effort), |item| item["reasoning"]["effort"].as_str())
                    == self.reasoning["effort"].as_str()
        });
        if let Some(effort) = baseline {
            options["reasoning"]["effort"] = json!(effort);
        }
        // Preserve the injection layout (bare names, status and result arrays).
        // Only the live suffix went through app-server output/callback adapters.
        for item in live {
            if item["type"] == "function_call_output"
                && item["name"].is_null()
                && let Some([part]) = item["output"].as_array().map(Vec::as_slice)
                && part["type"] == "input_text"
                && part["text"].is_string()
                && part.as_object().is_some_and(|fields| fields.len() == 2)
            {
                // App-server stores a single text callback as a string. Keep
                // multipart, annotated and media results intact on the wire.
                let output = &mut item.to_mut()["output"];
                *output = output[0]["text"].take();
            }
        }
        let mut projected = projected.into_iter();
        let before = input.len();
        input.extend(
            projected
                .by_ref()
                .take(injected_items)
                .filter(|item| baseline.is_none() || !is_update(item)),
        );
        let live_start = input.len();
        let filtered_updates = injected_items - (live_start - before);
        input.extend(projected);
        input.push(Cow::Owned(json!({"type":"compaction_trigger"})));
        Some(CompactionProjection {
            input,
            live_start,
            filtered_updates,
        })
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
            {"type":"custom_tool_call_output","call_id":"c","id":"ctco_test","output":[{"type":"input_text","text":"done"}]},
            catalog,
            {"type":"function_call","namespace":"other","name":"echo","call_id":"f","arguments":"{}"},
            {"type":"function_call_output","call_id":"f","output":[{"type":"input_text","text":"ok"},{"type":"input_text","text":"more"}]},
            {"role":"assistant","status":"completed","phase":"final_answer","internal_chat_message_metadata_passthrough":"opaque",
             "content":[{"type":"output_text","text":"done","logprobs":[],"annotations":[]}]},
            {"type":"compaction_trigger"}]}),
        );
        let input = r
            .matched_compaction_input(&history, &mut options, true, 0)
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
        assert_eq!(input[3]["namespace"], "functions");
        assert_eq!(input[5]["namespace"], "functions");
        assert!(input[4].get("namespace").is_none());
        assert_eq!(input[3]["arguments"], json!({"input":"hello"}).to_string());
        assert_eq!(input[4]["type"], "function_call_output");
        assert_eq!(input[4]["output"], "done");
        assert_eq!(history[3]["output"][0]["text"], "done");
        assert_eq!(input[6]["output"], history[6]["output"]);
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
    fn injected_items_keep_the_rpc_layout_then_live_callbacks_use_the_lite_layout() {
        let catalog = json!({"type":"additional_tools","role":"developer","tools":[
            {"type":"namespace","name":"functions","description":"","tools":[
                {"type":"custom","name":"exec","description":"Run","format":{"type":"text"}}]}]});
        let call = |id: &str| json!({"type":"custom_tool_call","namespace":"functions","name":"exec","call_id":id,"input":"hello"});
        let result = |id: &str| json!({"type":"custom_tool_call_output","call_id":id,"output":[{"type":"input_text","text":"done"}]});
        let reply = json!({"role":"assistant","status":"completed","content":[{"type":"output_text","text":"ok"}]});
        let (request, history, mut options) = resolve(json!({"model":"m","input":[
            catalog, call("prior"), result("prior"), reply, catalog, {"role":"user","content":"now"},
            call("live"), result("live"), reply, {"type":"compaction_trigger"}]}));
        let original = options.clone();
        assert!(
            request
                .matched_compaction_input(&history, &mut options, true, 8)
                .is_none()
        );
        assert_eq!(options, original);
        let input = request
            .matched_compaction_input(&history, &mut options, true, 4)
            .unwrap();
        assert_eq!(input.len(), 9);
        assert_eq!(input[1]["type"], "function_call");
        assert!(input[1].get("namespace").is_none());
        assert_eq!(input[2]["output"], history[2]["output"]);
        assert_eq!(input[3]["status"], "completed");
        assert_eq!(input[5]["namespace"], "functions");
        assert_eq!(input[6]["output"], "done");
        assert!(input[7].get("status").is_none());
        assert_eq!(history[7]["output"][0]["text"], "done");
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
            .matched_compaction_input(&history, &mut projected, false, 0)
            .unwrap();
        assert_eq!(projected["tools"][0]["type"], "function");
        assert_eq!(projected["tools"][0]["name"], input[2]["name"]);
        assert!(input[2].get("namespace").is_none());
        assert_eq!(input[1].as_ref(), &history[0]);
        assert!(!input.iter().any(|v| v["type"] == "additional_tools"));
        let original = options.clone();
        history[1]["encrypted_function_args"] = json!("sealed");
        assert!(
            r.matched_compaction_input(&history, &mut options, false, 0)
                .is_none()
        );
        assert_eq!(options, original);
    }

    #[test]
    fn split_desktop_catalog_uses_the_generation_layout_without_reusing_a_fragment_id() {
        let fragment = |name: &str| {
            json!({"type":"additional_tools","role":"developer","id":format!("at_{name}"),
            "tools":[{"type":"namespace","name":"functions","description":"","tools":[{"type":"function","name":name}]}]})
        };
        let (request, history, mut options) = resolve(json!({"model":"m","input":[
            fragment("first"), fragment("second"), {"role":"user","content":"hello"},
            fragment("second"), {"type":"context_compaction","encrypted_content":"checkpoint"},
            {"type":"compaction_trigger"}]}));
        let items = request
            .matched_compaction_input(&history, &mut options, true, 0)
            .unwrap();
        assert_eq!(items.len(), 4);
        assert!(items[0].get("id").is_none());
        for (idx, registered) in request.dynamic_tools().iter().enumerate() {
            let member = &items[0]["tools"][0]["tools"][idx];
            assert_eq!(member["name"], registered["name"]);
            assert_eq!(member["parameters"], registered["inputSchema"]);
        }
        assert_eq!(items[1].as_ref(), &history[2]);
        assert_eq!(items[2].as_ref(), &history[4]);
        assert_eq!(items[3].as_ref(), &history[5]);
        assert_eq!(history[0]["id"], "at_first");
    }

    #[test]
    fn dynamic_catalog_falls_back_without_partial_rewrites() {
        let (r, history, mut options) = resolve(json!({"model":"m","instructions":"Guide",
            "tools":[{"type":"function","name":"later","parameters":{"type":"object"},"defer_loading":true}],
            "input":[{"role":"user","content":"hi"},{"type":"compaction_trigger"}]}));
        let original = options.clone();
        assert!(
            r.matched_compaction_input(&history, &mut options, true, 0)
                .is_none()
        );
        assert_eq!(options, original);
    }

    #[test]
    fn rebuilt_window_pins_first_effort_and_keeps_only_live_updates() {
        let update =
            |effort: &str| json!({"type":"configuration_update","reasoning":{"effort":effort}});
        for later in [None, Some("medium")] {
            let mut items = vec![
                json!({"role":"user","content":"first"}),
                update("low"),
                update("xhigh"),
                json!({"role":"user","content":"rebuild"}),
            ];
            if let Some(effort) = later {
                items.push(update(effort));
            }
            items.push(json!({"type":"compaction_trigger"}));
            let (request, history, mut options) = resolve(
                json!({"model":"m","instructions":"Guide",
                "reasoning":{"effort":"high","context":"all_turns","summary":"auto"},"input":items}),
            );
            let original = history.clone();
            assert_eq!(request.reasoning["effort"], later.unwrap_or("xhigh"));
            let projection = request
                .compaction_projection(&history, &mut options, true, 4, Some("xhigh"))
                .unwrap();
            assert_eq!(
                options["reasoning"],
                json!({"effort":"xhigh","context":"all_turns","summary":"auto"})
            );
            assert_eq!(projection.filtered_updates, 2);
            assert_eq!(projection.live_start, 3);
            assert_eq!(*projection.input[1], history[0]);
            assert_eq!(*projection.input[2], history[3]);
            assert_eq!(
                projection.input[3..],
                history[4..].iter().map(Cow::Borrowed).collect::<Vec<_>>()
            );
            assert_eq!(history, original);
        }
    }

    #[test]
    fn live_effort_update_keeps_the_first_standard_effort_only_on_the_wire() {
        for (initial, update, expected) in [
            (json!("high"), json!("xhigh"), "high"),
            (json!("xhigh"), json!("xhigh"), "high"),
            (json!("high"), json!(2048), "2048"),
        ] {
            let (request, history, mut options) = resolve(json!({"model":"m",
                "reasoning":{"context":"all_turns","effort":initial},
                "input":[{"role":"user","content":"hello"},
                    {"type":"configuration_update","reasoning":{"effort":update}},
                    {"type":"compaction_trigger"}]}));
            let projection = request
                .compaction_projection(&history, &mut options, true, 1, Some("high"))
                .unwrap();
            assert_eq!(options["reasoning"]["effort"], expected);
            assert_eq!(
                request.reasoning["effort"],
                history[1]["reasoning"]["effort"]
            );
            assert_eq!(projection.filtered_updates, 0);
            assert_eq!(projection.input[1].as_ref(), &history[1]);
        }
    }

    #[test]
    fn compaction_keeps_unverified_or_live_effort_updates() {
        for (injected, baseline, all_turns) in [
            (1, Some("high"), true),
            (2, None, true),
            (2, Some("low"), true),
            (2, Some("xhigh"), false),
        ] {
            let mut reasoning = json!({"effort":"high"});
            if all_turns {
                reasoning["context"] = json!("all_turns");
            }
            let (request, history, mut options) = resolve(
                json!({"model":"m","reasoning":reasoning,"input":[
                {"role":"user","content":"first"}, {"type":"configuration_update","reasoning":{"effort":"xhigh"}},
                {"type":"compaction_trigger"}]}),
            );
            let projection = request
                .compaction_projection(&history, &mut options, true, injected, baseline)
                .unwrap();
            assert_eq!(projection.filtered_updates, 0);
            assert_eq!(options["reasoning"], reasoning);
            assert_eq!(*projection.input[1], history[1]);
        }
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

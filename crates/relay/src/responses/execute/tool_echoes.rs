//! A callback answer being queued does not prove that it entered native history.
//! Check the completion and the raw transcript separately before retaining a
//! cancelled turn. Borrow the results and the exact messages queued after them.
use super::{continuation::Call, input_echoes::echoed_message};
use crate::responses::client_actions;
use serde_json::Value;
use std::collections::HashMap;

pub(super) struct ToolEchoes<'a> {
    // Each call can complete once and its raw output can be consumed once.
    pending: HashMap<String, bool>,
    // None permanently rules out recovery, without changing ordinary delivery.
    remaining: Option<&'a [Value]>,
}

impl<'a> ToolEchoes<'a> {
    pub(super) fn new(calls: &[Call], results: Option<&'a [Value]>) -> Self {
        Self {
            pending: calls.iter().map(|c| (c.id.clone(), false)).collect(),
            remaining: results.filter(|items| !calls.is_empty() && items.len() >= calls.len()),
        }
    }

    pub(super) fn confirmed(&self) -> bool {
        self.pending.is_empty() && matches!(self.remaining, Some([]))
    }

    // A completion or a raw echo is enough to stop waiting for the RPC
    // handoff. Reusing a transcript still requires both and the full content.
    pub(super) fn acknowledged(&self) -> bool {
        self.pending.values().all(|done| *done)
    }

    pub(super) fn verifiable(&self) -> bool {
        self.remaining.is_some()
    }

    // replies() does not transmit repeated fixed catalogs. Verify them with
    // the same request predicate. Keep every declaration in the client ledger.
    pub(super) fn skip_repeated_catalogs(&mut self, request: &super::Request) {
        while let Some((item, rest)) = self.remaining.and_then(<[Value]>::split_first)
            && request.repeated_catalog(item)
        {
            self.remaining = Some(rest);
        }
    }

    pub(super) fn consume(&mut self, method: &str, params: &Value, turn: &str) -> bool {
        let item = &params["item"];
        if method == "item/completed" && item["type"] == "dynamicToolCall" {
            if params["turnId"] == turn
                && item["status"] == "completed"
                && item["success"] == true
                && let Some(id) = item["id"].as_str()
                && let Some(done) = self.pending.get_mut(id)
                && !*done
            {
                *done = true;
                return true;
            }
            // Unexpected tool activity still goes through interrupt_safe_event.
            self.remaining = None;
            return false;
        }
        if method != "rawResponseItem/completed" {
            // Model output cannot precede the input it is supposed to consume.
            if !self.confirmed()
                && (method.starts_with("item/") || method == "rawResponse/completed")
            {
                self.remaining = None;
            }
            return false;
        }
        if !matches!(
            item["type"].as_str(),
            Some("function_call_output" | "custom_tool_call_output")
        ) {
            if self.pending.is_empty()
                && params["turnId"] == turn
                && let Some((expected, rest)) = self.remaining.and_then(<[Value]>::split_first)
                && (echoed_message(expected, item)
                    || super::continuation::echoed_mail(expected, item))
            {
                // Already counted as input. It is neither output nor a second
                // addition to the client's transcript.
                self.remaining = Some(rest);
                return true;
            }
            if !self.confirmed() || (item["type"] == "message" && item["role"] != "assistant") {
                self.remaining = None;
            }
            return false;
        }
        let Some(done) = item["call_id"]
            .as_str()
            .and_then(|id| self.pending.remove(id))
        else {
            self.remaining = None;
            return false;
        };
        // Suppress the same callback echoes as for uninterrupted requests. Only
        // verified, ordered results qualify for recovery. Custom tools are
        // registered as functions, so their native echo is a function output.
        self.remaining = self.remaining.and_then(|items| {
            let (expected, rest) = items.split_first()?;
            (done
                && params["turnId"] == turn
                && item["type"] == "function_call_output"
                && (item["status"].is_null() || item["status"] == "completed")
                && expected["call_id"] == item["call_id"]
                && ["encrypted_content", "encrypted_function_args", "agent"]
                    .iter()
                    .all(|&key| expected[key].is_null() && item[key].is_null())
                && match expected["type"].as_str() {
                    Some("function_call_output" | "custom_tool_call_output") => {
                        same_output(&expected["output"], &item["output"])
                    }
                    _ if client_actions::is_result(expected) => {
                        same_output(&client_actions::result_content(expected), &item["output"])
                    }
                    _ => false,
                })
            .then_some(rest)
        });
        true
    }
}

fn same_output(expected: &Value, actual: &Value) -> bool {
    if let Some(text) = expected.as_str() {
        return actual == text;
    }
    let Some(parts) = expected.as_array() else {
        return false;
    };
    // The native RPC flattens a single text part into a string.
    if actual.is_string() {
        return matches!(parts.as_slice(), [part] if part["type"] == "input_text" && part["text"] == *actual);
    }
    same_parts(parts, actual)
}

pub(super) fn same_parts(parts: &[Value], actual: &Value) -> bool {
    actual.as_array().is_some_and(|echo| {
        !parts.is_empty()
            && parts.len() == echo.len()
            && parts.iter().zip(echo).all(|(a, b)| same_part(a, b))
    })
}

// Request validation already checked each inline data URL. Compare it in place,
// including the MIME type and entire payload, without decoding or copying it.
fn same_part(expected: &Value, actual: &Value) -> bool {
    match expected["type"].as_str() {
        Some("input_text") => expected["text"].is_string() && expected == actual,
        Some("input_audio") => {
            expected["audio_url"]
                .as_str()
                .is_some_and(|url| url.starts_with("data:audio/"))
                && expected == actual
        }
        Some("input_image") => {
            // DynamicToolCallResponse carries only the URL. Codex can materialize
            // a default detail. Never override a client's explicit choice, and
            // keep the unmodified client part in the next-turn fingerprint.
            actual["type"] == "input_image"
                && actual.as_object().is_some_and(|fields| {
                    fields.len() == 2 + usize::from(fields.contains_key("detail"))
                })
                && (expected["detail"] == actual["detail"]
                    || (expected["detail"].is_null()
                        && matches!(actual["detail"].as_str(), Some("original" | "high"))))
                && expected["image_url"]
                    .as_str()
                    .is_some_and(|url| url.starts_with("data:image/"))
                && expected["image_url"] == actual["image_url"]
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(id: &str) -> Call {
        Call {
            id: id.into(),
            rpc_id: id.into(),
            name: "echo".into(),
            namespace: None,
            custom: false,
            arguments: [0; 32],
        }
    }

    fn completed(id: &str) -> Value {
        json!({"turnId":"t","item":{"type":"dynamicToolCall","id":id,"status":"completed","success":true}})
    }

    fn echo(id: &str, output: Value) -> Value {
        json!({"turnId":"t","item":{"type":"function_call_output","call_id":id,"output":output}})
    }

    #[test]
    fn action_echo_must_match_the_projected_client_result() {
        let url = "data:image/png;base64,YQ==";
        for result in [
            json!({"type":"computer_call_output","output":{"type":"computer_screenshot","image_url":url},"acknowledged_safety_checks":[{"id":"s"}]}),
            json!({"type":"video_read_call_output","output":{"frames":[{"timestamp_seconds":1,"image_url":url}],"audio":{"start_seconds":1,"audio_url":"data:audio/wav;base64,Yg=="}}}),
            json!({"type":"video_metadata_call_output","output":{"duration_seconds":2}}),
            json!({"type":"shell_call_output","output":[{"stdout":"ok","stderr":"","outcome":{"type":"exit","exit_code":0}}]}),
            json!({"type":"local_shell_call_output","output":"ok"}),
            json!({"type":"apply_patch_call_output","status":"completed","output":"ok"}),
        ] {
            let mut items = [result];
            items[0]["call_id"] = json!("a");
            for changed in [false, true] {
                let mut actual = client_actions::function_result(&items[0]);
                if changed {
                    if let Some(parts) = actual["output"].as_array_mut() {
                        parts[0]["text"] = json!("changed");
                    } else {
                        actual["output"] = json!("changed");
                    }
                }
                let mut checks = ToolEchoes::new(&[call("a")], Some(&items));
                checks.consume("item/completed", &completed("a"), "t");
                checks.consume(
                    "rawResponseItem/completed",
                    &json!({"turnId":"t","item":actual}),
                    "t",
                );
                assert_eq!(checks.confirmed(), !changed, "{}", items[0]["type"]);
            }
        }
    }

    #[test]
    fn mixed_results_require_complete_unchanged_media_in_order() {
        let parts = json!([
            {"type":"input_text","text":"first"},
            {"type":"input_image","image_url":"data:image/jpeg;base64,YQ==","detail":"original"},
            {"type":"input_text","text":"last"},
            {"type":"input_audio","audio_url":"data:audio/wav;base64,YQ=="}
        ]);
        let results = [json!({"type":"custom_tool_call_output","call_id":"a","output":parts})];
        for case in [
            "ok",
            "image",
            "audio",
            "detail",
            "no_detail",
            "extra_field",
            "missing",
            "duplicate",
            "reordered",
            "text_only",
            "placeholder",
        ] {
            let mut actual = parts.clone();
            match case {
                "image" => actual[1]["image_url"] = json!("data:image/jpeg;base64,Yg=="),
                "audio" => actual[3]["audio_url"] = json!("data:audio/wav;base64,Yg=="),
                "detail" => actual[1]["detail"] = json!("high"),
                "no_detail" => actual[1]["detail"] = Value::Null,
                "extra_field" => actual[1]["file_id"] = json!("file"),
                "missing" => actual.as_array_mut().unwrap().truncate(3),
                "duplicate" => actual.as_array_mut().unwrap().push(parts[3].clone()),
                "reordered" => actual.as_array_mut().unwrap().swap(1, 3),
                "text_only" => actual = json!([parts[0], parts[2]]),
                "placeholder" => actual[3] = json!({"type":"input_text","text":"audio omitted"}),
                _ => {}
            }
            let mut checks = ToolEchoes::new(&[call("a")], Some(&results));
            assert!(checks.consume("item/completed", &completed("a"), "t"));
            assert!(checks.consume("rawResponseItem/completed", &echo("a", actual), "t"));
            assert_eq!(checks.confirmed(), case == "ok", "{case}");
        }
    }

    #[test]
    fn only_an_unspecified_image_detail_can_take_a_native_default() {
        let image = json!([{"type":"input_image","image_url":"data:image/png;base64,YQ=="}]);
        assert!(same_output(&image, &image));
        for detail in ["original", "high", "low", "unknown"] {
            let mut echo = image.clone();
            echo[0]["detail"] = json!(detail);
            assert_eq!(
                same_output(&image, &echo),
                matches!(detail, "original" | "high")
            );
            assert!(!same_output(&echo, &image));
        }
        let opaque = json!([{"type":"encrypted_content","encrypted_content":"hidden"}]);
        assert!(!same_output(&opaque, &opaque));
    }

    #[test]
    fn all_results_must_enter_history_in_order_even_if_tools_finish_out_of_order() {
        let parts = json!([{"type":"input_text","text":"one"},{"type":"input_text","text":"two"}]);
        let results = [
            json!({"type":"function_call_output","call_id":"a","output":[{"type":"input_text","text":"A"}]}),
            json!({"type":"custom_tool_call_output","call_id":"b","output":parts}),
        ];
        let first = echo("a", json!("A"));
        let last = echo("b", parts);
        for reversed in [true, false] {
            let mut checks = ToolEchoes::new(&[call("a"), call("b")], Some(&results));
            for id in ["b", "a"] {
                assert!(checks.consume("item/completed", &completed(id), "t"));
            }
            let (one, two) = if reversed {
                (&last, &first)
            } else {
                (&first, &last)
            };
            assert!(checks.consume("rawResponseItem/completed", one, "t"));
            assert!(!checks.confirmed());
            assert!(checks.consume("rawResponseItem/completed", two, "t"));
            assert_eq!(checks.confirmed(), !reversed);
            assert!(!checks.consume("rawResponseItem/completed", two, "t"));
            assert!(!checks.confirmed());
        }
    }

    #[test]
    fn queued_text_requires_the_entire_ordered_native_transcript() {
        let result = json!({"type":"function_call_output","call_id":"a","output":"A"});
        let state = json!({"type":"message","id":"state","role":"developer",
            "content":[{"type":"input_text","text":"<command_sessions>running 17</command_sessions>"}],
            "internal_chat_message_metadata_passthrough":{"content_item_kinds":["exec.command_sessions"]}});
        let user =
            json!({"type":"message","role":"user","content":[{"type":"input_text","text":"more"}]});
        let items = [result, state.clone(), user.clone()];
        for case in [
            "ok",
            "missing",
            "before_result",
            "reordered",
            "changed",
            "wrong_role",
            "wrong_id",
            "wrong_turn",
            "unfinished",
            "hidden",
            "unexpected",
            "duplicate",
            "interleaved",
            "media",
        ] {
            let mut checks = ToolEchoes::new(&[call("a")], Some(&items));
            let mut first = json!({"turnId":"t","item":state});
            let mut last = json!({"turnId":"t","item":user});
            last["item"]["id"] = json!("generated");
            last["item"]["internal_chat_message_metadata_passthrough"] =
                json!({"turn_id":"t","create_time":0.1});
            let raw = "rawResponseItem/completed";
            match case {
                "before_result" => {
                    checks.consume(raw, &first, "t");
                }
                "reordered" => std::mem::swap(&mut first, &mut last),
                "changed" => first["item"]["content"][0]["text"] = json!("changed"),
                "wrong_role" => first["item"]["role"] = json!("user"),
                "wrong_id" => first["item"]["id"] = json!("other"),
                "wrong_turn" => first["turnId"] = json!("other"),
                "unfinished" => first["item"]["status"] = json!("in_progress"),
                "hidden" => {
                    first["item"]["internal_chat_message_metadata_passthrough"]["executed_tool_calls"] =
                        json!([])
                }
                "media" => last["item"]["content"][0]["type"] = json!("input_image"),
                _ => {}
            }
            assert!(checks.consume("item/completed", &completed("a"), "t"));
            assert!(checks.consume(raw, &echo("a", json!("A")), "t"));
            assert!(!checks.confirmed());
            checks.consume(raw, &first, "t");
            if case == "interleaved" {
                checks.consume("item/agentMessage/delta", &json!({"turnId":"t"}), "t");
            }
            if case == "duplicate" {
                checks.consume(raw, &first, "t");
            }
            if case != "missing" {
                checks.consume(raw, &last, "t");
            }
            if case == "unexpected" {
                checks.consume(raw, &last, "t");
            }
            assert_eq!(checks.confirmed(), case == "ok", "{case}");
        }
    }

    #[test]
    fn unverified_results_never_enable_interrupt_recovery() {
        let result = json!({"type":"function_call_output","call_id":"a","output":"A"});
        for case in [
            "ok",
            "missing",
            "failed",
            "duplicate",
            "wrong_id",
            "wrong_turn",
            "changed",
            "invalid_url",
            "hidden",
            "extra",
        ] {
            let mut items = vec![result.clone()];
            let mut done = completed("a");
            let mut raw = echo("a", json!("A"));
            match case {
                "failed" => done["item"]["success"] = json!(false),
                "wrong_id" => done["item"]["id"] = json!("other"),
                "wrong_turn" => raw["turnId"] = json!("other"),
                "changed" => raw["item"]["output"] = json!("B"),
                "invalid_url" => {
                    items[0]["output"] = json!([{"type":"input_image","image_url":"image"}]);
                    raw["item"] = items[0].clone();
                }
                "hidden" => raw["item"]["encrypted_content"] = json!("opaque"),
                "extra" => items.push(json!({"type":"message","role":"developer"})),
                _ => {}
            }
            let mut checks = ToolEchoes::new(&[call("a")], Some(&items));
            if case != "missing" {
                checks.consume("item/completed", &done, "t");
            }
            if case == "duplicate" {
                assert!(!checks.consume("item/completed", &done, "t"));
            }
            assert!(!checks.confirmed());
            assert!(checks.consume("rawResponseItem/completed", &raw, "t"));
            assert_eq!(checks.confirmed(), case == "ok", "{case}");
        }
    }
}

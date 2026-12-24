use super::*;
#[test]
fn tool_only_responses_record_first_output_without_text() {
    let request = Request::parse(json!({"model":"m","input":"test","tools":[
        {"type":"function","name":"echo"},
        {"type":"custom","name":"exec"},
        {"type":"tool_search","execution":"client"},
        {"type":"web_search"}
    ]}))
    .unwrap();
    for item in [
        json!({"type":"function_call","id":"fc","call_id":"call","name":"echo","arguments":"{}"}),
        json!({"type":"custom_tool_call","id":"custom","call_id":"call","name":"exec","input":""}),
        json!({"type":"function_call","id":"adapted","call_id":"call","name":"exec","arguments":"{\"input\":\"run\"}"}),
        json!({"type":"function_call","id":"search","call_id":"call","name":super::super::tool_catalog::SEARCH_NAME,"arguments":"{}"}),
        json!({"type":"tool_search_call","id":"search","call_id":"call","execution":"client","arguments":{}}),
        json!({"type":"tool_search_output","id":"search_output","tools":[]}),
        json!({"type":"web_search_call","id":"web","status":"completed"}),
    ] {
        let mut output = Output::new(&request);
        output.created();
        assert!(
            output
                .summary("t", "turn")
                .unwrap()
                .first_delta_at
                .is_none()
        );
        let before = crate::now_ms();
        let event = json!({"method":"rawResponseItem/completed","params":{"item":item}});
        let events = output.consume(&event, &request).unwrap();
        assert!(!events.is_empty());
        let summary = output.summary("t", "turn").unwrap();
        let first = summary
            .first_delta_at
            .expect("tool output must have a timestamp");
        assert!((before..=crate::now_ms()).contains(&first));
        assert_eq!(summary.delta_count, 0);
        assert_eq!(output.completed().unwrap()["type"], "response.completed");

        // A later tool must not replace an earlier text or tool timestamp.
        let mut output = Output::new(&request);
        output.first = Some(1);
        output.consume(&event, &request).unwrap();
        assert_eq!(output.summary("t", "turn").unwrap().first_delta_at, Some(1));
    }
}

#[test]
fn metadata_and_rejected_tools_do_not_record_first_output() {
    let request = Request::parse(json!({"model":"m","input":"test"})).unwrap();
    for item in [
        json!({"type":"additional_tools","id":"config","tools":[]}),
        json!({"type":"reasoning","id":"reason","summary":[],"encrypted_content":"opaque"}),
    ] {
        let mut output = Output::new(&request);
        output
            .consume(
                &json!({"method":"rawResponseItem/completed","params":{"item":item}}),
                &request,
            )
            .unwrap();
        assert!(
            output
                .summary("t", "turn")
                .unwrap()
                .first_delta_at
                .is_none()
        );
    }
    let mut output = Output::new(&request);
    assert!(output.consume(&json!({"method":"rawResponseItem/completed","params":{"item":{
        "type":"function_call","id":"fc","call_id":"call","name":"unregistered","arguments":"{}"
    }}}), &request).is_err());
    assert!(
        output
            .summary("t", "turn")
            .unwrap()
            .first_delta_at
            .is_none()
    );
}

#[test]
fn duplicate_or_invalid_call_ids_fail_before_forwarding_the_call() {
    let r = Request::parse(json!({"model":"m","input":"test","tools":[{"type":"function","name":"echo"},{"type":"tool_search","execution":"client"}]})).unwrap();
    let call = json!({"method":"rawResponseItem/completed","params":{"item":{"type":"function_call","id":"one","name":"echo","call_id":"same","arguments":"{}"}}});
    let mut output = Output::new(&r);
    output.consume(&call, &r).unwrap();
    let mut second = call.clone();
    second["params"]["item"]["id"] = json!("two");
    assert_eq!(
        output.consume(&second, &r).unwrap_err().code,
        "UPSTREAM_INVALID_RESPONSE"
    );
    assert_eq!(output.items.len(), 1);
    for id in ["".to_owned(), "x".repeat(257)] {
        second["params"]["item"]["call_id"] = json!(id);
        assert!(Output::new(&r).consume(&second, &r).is_err());
    }
    let search = json!({"method":"rawResponseItem/completed","params":{"item":{"type":"tool_search_call","id":"search","execution":"client","call_id":"same","arguments":{}}}});
    assert!(output.consume(&search, &r).is_err());
    let mut disabled = r;
    disabled.tool_choice = json!("none");
    assert_eq!(
        Output::new(&disabled)
            .consume(&search, &disabled)
            .unwrap_err()
            .code,
        "NATIVE_TOOL_SCOPE"
    );
}
#[test]
fn interrupted_response_drops_partial_items_and_is_not_success() {
    let r = Request::parse(json!({"model":"m","input":"hi"})).unwrap();
    let mut output = Output::new(&r);
    output.consume(&json!({"method":"item/agentMessage/delta","params":{"itemId":"partial","delta":"unfinished"}}),&r).unwrap();
    output.interrupted();
    let event = output.completed().unwrap();
    assert_eq!(event["type"], "response.incomplete");
    assert_eq!(
        event["response"]["incomplete_details"]["reason"],
        "interrupted"
    );
    assert_eq!(event["response"]["output"], json!([]));
    assert!(event["response"]["usage"].is_null());
}
#[test]
fn interleaved_items_preserve_escaped_text_and_unicode() {
    let request = Request::parse(json!({"model":"m","input":"hi"})).unwrap();
    let mut output = Output::new(&request);
    let delta = |id: &str, n: usize, text: &str| {
        json!({
            "method":"item/reasoning/summaryTextDelta",
            "params":{"itemId":id,"summaryIndex":n,"delta":text}
        })
    };
    for event in [
        delta("r", 0, "中文🚀"),
        json!({"method":"item/agentMessage/delta","params":{"itemId":"msg","delta":"a\n\t"}}),
        delta("r", 1, ""),
        delta("r", 1, "\0\"\\\n"),
        delta("r", 0, "tail"),
        json!({"method":"rawResponseItem/completed","params":{"item":{
            "type":"message","role":"assistant","id":"msg","encrypted_content":"hidden",
            "content":[{"type":"output_text","text":"a\n\tb"}]}}}),
        delta("r", 1, "\r"),
    ] {
        output.consume(&event, &request).unwrap();
    }
    assert_eq!(output.items()[0]["summary"][0]["text"], "中文🚀tail");
    assert_eq!(output.items()[1]["content"][0]["text"], "a\n\tb");
}
#[test]
fn reasoning_deltas_are_not_repeated_and_native_fields_survive() {
    let r = Request::parse(json!({"model":"m","input":"hi"})).unwrap();
    let mut output = Output::new(&r);
    let mut events=output.consume(&json!({"method":"item/reasoning/summaryTextDelta","params":{"itemId":"reason","summaryIndex":0,"delta":"First "}}),&r).unwrap();
    let raw = json!({"type":"reasoning","id":"reason","summary":[{"type":"summary_text","text":"First second"}],"content":[{"type":"reasoning_text","text":"opaque reasoning"}],"internal_chat_message_metadata_passthrough":{"turn_id":"original"}});
    events.extend(
        output
            .consume(
                &json!({"method":"rawResponseItem/completed","params":{"item":raw}}),
                &r,
            )
            .unwrap(),
    );
    let deltas = events
        .iter()
        .filter(|e| e["type"] == "response.reasoning_summary_text.delta")
        .map(|e| e["delta"].as_str().unwrap())
        .collect::<String>();
    assert_eq!(deltas, "First second");
    let response = output.completed().unwrap();
    assert_eq!(response["response"]["output"][0], raw);
}
#[test]
fn opaque_output_can_exceed_the_old_body_limit() {
    let request = Request::parse(json!({"model":"m","input":"hello"})).unwrap();
    let mut output = Output::new(&request);
    output.consume(&json!({"method":"rawResponseItem/completed","params":{"item":{"type":"message","id":"large","role":"assistant","encrypted_content":"x".repeat(crate::media::BODY_LIMIT),"content":[{"type":"output_text","text":"small"}]}}}),&request).unwrap();
    assert_eq!(
        output.items()[0]["encrypted_content"]
            .as_str()
            .unwrap()
            .len(),
        crate::media::BODY_LIMIT
    );
}
#[test]
fn incomplete_items_and_opaque_metadata_are_never_reported_as_success() {
    let request = Request::parse(json!({"model":"m","input":"hello"})).unwrap();
    let mut output = Output::new(&request);
    output.consume(&json!({"method":"rawResponseItem/completed","params":{"item":{"type":"message","id":"partial","role":"assistant","status":"incomplete","encrypted_content":"opaque","content":[{"type":"output_text","text":"partial"}]}}}),&request).unwrap();
    let event = output.completed().unwrap();
    assert_eq!(event["type"], "response.incomplete");
    assert_eq!(event["response"]["status"], "incomplete");
    assert_eq!(
        event["response"]["output"][0]["encrypted_content"],
        "opaque"
    );
    assert_eq!(output.summary("t", "turn").unwrap().outcome, "incomplete");
}
#[test]
fn response_model_requires_an_explicit_native_report() {
    let request = json_request();
    let mut output = Output::new(&request);
    assert!(
        output
            .summary("thread", "turn")
            .unwrap()
            .response_model
            .is_none()
    );
    output
        .consume(
            &json!({"method":"model/rerouted","params":{"toModel":"gpt-6.1-sol"}}),
            &request,
        )
        .unwrap();
    assert_eq!(
        output
            .summary("thread", "turn")
            .unwrap()
            .response_model
            .as_deref(),
        Some("gpt-6.1-sol")
    );
    for invalid in [
        json!(null),
        json!(""),
        json!("x".repeat(257)),
        json!("not a model\n"),
    ] {
        output
            .consume(
                &json!({"method":"model/rerouted","params":{"toModel":invalid}}),
                &request,
            )
            .unwrap();
        assert_eq!(
            output
                .summary("thread", "turn")
                .unwrap()
                .response_model
                .as_deref(),
            Some("gpt-6.1-sol")
        );
    }
}

fn json_request() -> Request {
    Request::parse(
        json!({"model":"m","input":"return JSON","text":{"format":{"type":"json_object"}}}),
    )
    .unwrap()
}
fn message(text: &str, phase: &str) -> Value {
    json!({"method":"rawResponseItem/completed","params":{"item":{
        "type":"message","id":format!("m_{phase}"),"role":"assistant","phase":phase,
        "content":[{"type":"output_text","text":text}]
    }}})
}
#[test]
fn json_mode_buffers_partial_text_and_validates_before_emission() {
    let request = json_request();
    let mut output = Output::new(&request);
    let mut events = output.created();
    assert!(output.consume(&json!({"method":"item/agentMessage/delta","params":{"itemId":"m_final_answer","delta":"{\"ok\":"}}), &request).unwrap().is_empty());
    assert!(
        output
            .consume(&message("Working on it", "commentary"), &request)
            .unwrap()
            .is_empty()
    );
    events.extend(
        output
            .consume(&message("{\"ok\":true}", "final_answer"), &request)
            .unwrap(),
    );
    let done = output.completed().unwrap();
    assert_eq!(done["response"]["output"].as_array().unwrap().len(), 1);
    assert_eq!(
        done["response"]["output"][0]["content"][0]["text"],
        "{\"ok\":true}"
    );
    events.push(done);
    for (i, event) in events.iter().enumerate() {
        assert_eq!(event["sequence_number"], i);
    }
    let deltas: Vec<_> = events
        .iter()
        .filter(|e| e["type"] == "response.output_text.delta")
        .collect();
    assert_eq!(deltas.len(), 1);
    assert_eq!(deltas[0]["delta"], "{\"ok\":true}");
}
#[test]
fn json_mode_rejects_invalid_or_non_object_output_without_text_events() {
    for text in [
        "plain text",
        "[1,2]",
        "null",
        "true",
        "```json\n{}\n```",
        "{\"ok\":",
        "{} {}",
    ] {
        let request = json_request();
        let mut output = Output::new(&request);
        let error = output
            .consume(&message(text, "final_answer"), &request)
            .unwrap_err();
        assert_eq!(error.code, "UPSTREAM_INVALID_RESPONSE");
        assert!(output.items.is_empty());
        assert!(output.completed().is_err());
    }
}
#[test]
fn json_mode_keeps_real_tool_calls() {
    let request = Request::parse(json!({"model":"m","input":"return JSON",
        "text":{"format":{"type":"json_object"}},"tools":[{"type":"function","name":"echo"}]
    }))
    .unwrap();
    let mut output = Output::new(&request);
    output
        .consume(
            &json!({"method":"rawResponseItem/completed","params":{"item":{
                "type":"function_call","id":"fc","call_id":"call","name":"echo","arguments":"{}"
            }}}),
            &request,
        )
        .unwrap();
    assert_eq!(
        output.completed().unwrap()["response"]["output"][0]["type"],
        "function_call"
    );
}
#[test]
fn json_mode_does_not_complete_reasoning_only_or_multiple_objects() {
    let request = json_request();
    let mut output = Output::new(&request);
    output
        .consume(
            &json!({"method":"rawResponseItem/completed","params":{"item":{
                "type":"reasoning","id":"r","summary":[]
            }}}),
            &request,
        )
        .unwrap();
    assert!(output.completed().is_err());
    output
        .consume(&message("{}", "final_answer"), &request)
        .unwrap();
    let mut second = message("{}", "final_answer");
    second["params"]["item"]["id"] = json!("second");
    output.consume(&second, &request).unwrap();
    assert!(output.completed().is_err());
}
#[test]
fn parallel_calls_and_reasoning_keep_native_data_and_order() {
    let request=Request::parse(json!({"model":"m","input":"test","tools":[{"type":"function","name":"echo","parameters":{"type":"object"}}]})).unwrap();
    let mut output = Output::new(&request);
    let mut events = output.created();
    for item in [
        json!({"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"summary"}],"content":[{"type":"text","text":"provider reasoning"}],"encrypted_content":"opaque-native","internal_chat_message_metadata_passthrough":{"turn_id":"turn-1"}}),
        json!({"type":"function_call","id":"fc_1","call_id":"call_1","name":"echo","arguments":"{\"value\":1}"}),
        json!({"type":"function_call","id":"fc_2","call_id":"call_2","name":"echo","arguments":"{\"value\":2}"}),
    ] {
        events.extend(
            output
                .consume(
                    &json!({"method":"rawResponseItem/completed","params":{"item":item}}),
                    &request,
                )
                .unwrap(),
        );
    }
    assert!(output.has_calls());
    let done = output.completed().unwrap();
    assert_eq!(
        done["response"]["output"][0]["encrypted_content"],
        "opaque-native"
    );
    assert_eq!(
        done["response"]["output"][0]["content"][0]["text"],
        "provider reasoning"
    );
    assert_eq!(
        done["response"]["output"][0]["internal_chat_message_metadata_passthrough"]["turn_id"],
        "turn-1"
    );
    assert_eq!(done["response"]["output"][2]["call_id"], "call_2");
    assert_eq!(done["response"]["usage"], Value::Null);
    events.push(done);
    for (i, e) in events.iter().enumerate() {
        assert_eq!(e["sequence_number"], i);
    }
    let indices = events
        .iter()
        .filter(|e| e["type"] == "response.output_item.done")
        .map(|e| e["output_index"].as_u64().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(indices, vec![0, 1, 2]);
}
#[test]
fn mismatched_stream_text_and_unregistered_tools_fail() {
    let request = Request::parse(json!({"model":"m","input":"test"})).unwrap();
    let mut output = Output::new(&request);
    output.consume(&json!({"method":"item/agentMessage/delta","params":{"itemId":"msg_1","delta":"prefix"}}),&request).unwrap();
    assert!(output.completed().is_err());
    assert!(output.consume(&json!({"method":"rawResponseItem/completed","params":{"item":{"type":"message","id":"msg_1","role":"assistant","content":[{"type":"output_text","text":"different"}]}}}),&request).is_err());
    assert!(output.consume(&json!({"method":"rawResponseItem/completed","params":{"item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"unregistered","arguments":"{}"}}}),&request).is_err());
}

#[test]
fn native_functions_namespace_maps_only_registered_bare_tools() {
    let request = Request::parse(
        json!({"model":"m","input":"test","tools":[{"type":"function","name":"echo"}]}),
    )
    .unwrap();
    for (namespace, name, accepted) in [
        ("functions", "echo", true),
        ("other", "echo", false),
        ("functions", "exec", false),
    ] {
        let mut output = Output::new(&request);
        let event = json!({"method":"rawResponseItem/completed","params":{"item":{"type":"function_call","id":"fc","call_id":"call","namespace":namespace,"name":name,"arguments":"{}"}}});
        assert_eq!(output.consume(&event, &request).is_ok(), accepted);
        if accepted {
            let result = output.completed().unwrap();
            assert_eq!(result["response"]["output"][0]["name"], "echo");
            assert!(result["response"]["output"][0].get("namespace").is_none());
        }
    }
}

#[test]
fn omitted_functions_namespace_restores_desktop_exec_and_history() {
    let request = Request::parse(json!({"model":"m","input":"获取电脑配置","tools":[
        {"type":"namespace","name":"functions","description":"Desktop tools","tools":[
            {"type":"custom","name":"exec","format":{"type":"text"}},
            {"type":"function","name":"wait"}
        ]}
    ]}))
    .unwrap();
    let input = "text(await tools.exec_command({cmd: \"Get-ComputerInfo\"}));\n";
    for mut raw in [
        json!({"type":"custom_tool_call","id":"exec_item","call_id":"exec_call","name":"exec","input":input}),
        json!({"type":"function_call","id":"exec_item","call_id":"exec_call","name":"exec","arguments":json!({"input":input}).to_string()}),
        json!({"type":"function_call","id":"wait_item","call_id":"wait_call","name":"wait","arguments":"{\"cell_id\":\"cell\"}"}),
    ] {
        for null_namespace in [false, true] {
            if null_namespace {
                raw["namespace"] = Value::Null;
            }
            let event = json!({"method":"rawResponseItem/completed","params":{"item":raw}});
            let mut output = Output::new(&request);
            let events = output.consume(&event, &request).unwrap();
            let response = output.completed().unwrap();
            let item = &response["response"]["output"][0];
            assert_eq!(item["namespace"], "functions");
            assert_eq!(item["name"], raw["name"]);
            assert_eq!(item["call_id"], raw["call_id"]);
            assert!(events.iter().any(
                |event| event["type"] == "response.output_item.done" && event["item"] == *item
            ));
            let custom = raw["name"] == "exec";
            if custom {
                assert_eq!(item["type"], "custom_tool_call");
                assert_eq!(item["input"], input);
                assert!(events.iter().any(|event| event["type"]
                    == "response.custom_tool_call_input.delta"
                    && event["delta"] == input));
            } else {
                assert_eq!(item["arguments"], raw["arguments"]);
            }
            let continued = Request::parse(json!({"model":"m","tools":request.tools,"input":[
                item,
                {"type":if custom {"custom_tool_call_output"} else {"function_call_output"},"call_id":item["call_id"],"output":"CLIENT_RESULT"}
            ]})).unwrap();
            let native = super::super::tool_catalog::native_history_with_catalog(
                &continued.input,
                false,
                &continued.tools,
            );
            let declarations = super::super::tool_catalog::native(&continued.tools);
            assert_eq!(native[0]["namespace"], declarations[0]["name"]);
            assert_eq!(native[1]["output"], "CLIENT_RESULT");
            assert!(native[1].get("name").is_none());
        }
    }
}

#[test]
fn custom_tool_calls_restore_freeform_json_and_sse_payloads() {
    let request = Request::parse(json!({"model":"m","input":[
        {"type":"additional_tools","role":"developer","tools":[{"type":"custom","name":"exec"}]},
        {"role":"user","content":"run"}
    ]}))
    .unwrap();
    let input = "const s = \"中文\";\ntext(s);";
    let event = json!({"method":"rawResponseItem/completed","params":{"item":{
        "type":"function_call","id":"fc","call_id":"call","namespace":"functions","name":"exec",
        "arguments":json!({"input":input}).to_string()
    }}});
    let mut output = Output::new(&request);
    let events = output.consume(&event, &request).unwrap();
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "response.custom_tool_call_input.delta" && e["delta"] == input)
    );
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "response.custom_tool_call_input.done" && e["input"] == input)
    );
    let completed = output.completed().unwrap();
    let item = &completed["response"]["output"][0];
    assert_eq!(item["type"], "custom_tool_call");
    let wire_id = item["id"].as_str().unwrap();
    assert!(wire_id.starts_with("ctc_"));
    assert_ne!(item["id"], "fc");
    for event in &events {
        if event["type"] == "response.output_item.added"
            || event["type"] == "response.output_item.done"
        {
            assert_eq!(event["item"]["id"], wire_id);
        } else {
            assert_eq!(event["item_id"], wire_id);
        }
    }
    assert_eq!(item["call_id"], "call");
    assert_eq!(item["input"], input);
    assert!(item.get("arguments").is_none());
    assert!(item.get("namespace").is_none());
    let mut malformed = event;
    malformed["params"]["item"]["arguments"] = json!("{}");
    assert!(Output::new(&request).consume(&malformed, &request).is_err());
}

#[test]
fn translated_tool_search_uses_a_typed_item_id_and_keeps_the_callback_id() {
    let request = Request::parse(json!({"model":"m","input":"search",
        "tools":[{"type":"tool_search","execution":"client"}]}))
    .unwrap();
    let raw = json!({"type":"function_call","id":"fc_search","call_id":"call_search",
        "name":super::super::tool_catalog::SEARCH_NAME,"arguments":"{}"});
    let mut output = Output::new(&request);
    let events = output
        .consume(
            &json!({"method":"rawResponseItem/completed","params":{"item":raw}}),
            &request,
        )
        .unwrap();
    let response = output.completed().unwrap();
    let item = &response["response"]["output"][0];
    assert_eq!(item["type"], "tool_search_call");
    assert!(item["id"].as_str().unwrap().starts_with("tsc_"));
    assert_eq!(item["call_id"], "call_search");
    assert!(events.iter().all(|event| event["item"]["id"] == item["id"]));
}

#[test]
fn native_custom_calls_yield_exact_client_image_code_and_preserve_identity() {
    let input = "const result = await tools.image_gen__imagegen({prompt: \"画蓝鲸\"});\ngeneratedImage(result);\n";
    for namespace in [
        None,
        Some("functions"),
        Some("image_gen"),
        Some("mcp__images"),
    ] {
        let mut tool = json!({"type":"custom","name":"exec","format":{"type":"text"}});
        if let Some(namespace) = namespace {
            tool = json!({"type":"namespace","name":namespace,"description":"Client image tools","tools":[tool]});
        }
        let request = Request::parse(json!({"model":"m","input":[
            {"type":"additional_tools","role":"developer","tools":[tool]},
            {"role":"user","content":"Draw an image on the client"}
        ]}))
        .unwrap();
        let declarations = super::super::tool_catalog::native(&request.tools);
        let native_namespace = if namespace.is_some() {
            declarations[0]["name"].as_str()
        } else {
            Some("functions")
        };
        let raw = json!({"type":"custom_tool_call","id":"custom_image","call_id":"image_call","name":"exec","namespace":native_namespace,"input":input,"encrypted_content":"opaque","internal_chat_message_metadata_passthrough":{"key":"value"}});
        let event = json!({"method":"rawResponseItem/completed","params":{"item":raw}});
        let mut output = Output::new(&request);
        let events = output.consume(&event, &request).unwrap();
        assert!(
            output.has_calls(),
            "must yield control at the model response boundary"
        );
        assert!(
            !output.can_retain_tools(),
            "freeform calls have no function callback"
        );
        assert_eq!(
            events
                .iter()
                .map(|e| e["type"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec![
                "response.output_item.added",
                "response.custom_tool_call_input.delta",
                "response.custom_tool_call_input.done",
                "response.output_item.done"
            ]
        );
        assert_eq!(events[1]["delta"], input);
        assert_eq!(events[2]["input"], input);
        let response = output.completed().unwrap();
        let item = &response["response"]["output"][0];
        assert_eq!(item["type"], "custom_tool_call");
        assert_eq!(item["id"], "custom_image");
        assert_eq!(item["call_id"], "image_call");
        assert_eq!(item["namespace"].as_str(), namespace);
        assert_eq!(item["input"], input);
        assert_eq!(item["encrypted_content"], "opaque");
        let mut original = event.clone();
        original["params"]["item"]["namespace"] = json!(namespace);
        let mut direct = Output::new(&request);
        direct.consume(&original, &request).unwrap();
        assert_eq!(direct.completed().unwrap()["response"]["output"][0], *item);
        let mut history = request.input.clone();
        history.push(item.clone());
        history.push(json!({"type":"custom_tool_call_output","call_id":"image_call","output":"CLIENT_GENERATED_IMAGE"}));
        let continued = Request::parse(json!({"model":"m","input":history})).unwrap();
        assert!(
            continued
                .input
                .iter()
                .any(|i| i["output"] == "CLIENT_GENERATED_IMAGE")
        );
    }
}

#[test]
fn native_custom_calls_cannot_bypass_tool_scope_or_output_limits() {
    let event = json!({"method":"rawResponseItem/completed","params":{"item":{
        "type":"custom_tool_call","id":"custom","call_id":"call","name":"exec","input":"arbitrary code is client input"
    }}});
    for request in [
        json!({"model":"m","input":"draw","tools":[]}),
        json!({"model":"m","input":"draw","tools":[{"type":"function","name":"exec"}]}),
        json!({"model":"m","input":"draw","tools":[{"type":"custom","name":"exec"}],"tool_choice":"none"}),
    ] {
        let request = Request::parse(request).unwrap();
        assert_eq!(
            Output::new(&request)
                .consume(&event, &request)
                .unwrap_err()
                .code,
            "NATIVE_TOOL_SCOPE"
        );
    }
    let request = Request::parse(
        json!({"model":"m","input":"draw","tools":[{"type":"custom","name":"exec"}]}),
    )
    .unwrap();
    let mut malformed = event.clone();
    malformed["params"]["item"]["input"] = json!({"not":"text"});
    assert_eq!(
        Output::new(&request)
            .consume(&malformed, &request)
            .unwrap_err()
            .code,
        "UPSTREAM_INVALID_RESPONSE"
    );
    let mut large = event;
    large["params"]["item"]["input"] = Value::String("x".repeat(crate::media::BODY_LIMIT + 1));
    let mut output = Output::new(&request);
    output.consume(&large, &request).unwrap();
    assert_eq!(
        output.items()[0]["input"].as_str().unwrap().len(),
        crate::media::BODY_LIMIT + 1
    );
}

#[test]
fn new_model_output_counts_even_when_a_provider_reuses_response_ids() {
    let request = Request::parse(json!({"model":"m","input":"hello"})).unwrap();
    let mut output = Output::new(&request);
    let completed = json!({"method":"rawResponse/completed",
        "params":{"responseId":"fixed","usage":{"inputTokens":10,"outputTokens":2,"totalTokens":12}}});
    for id in ["a", "b"] {
        output
            .consume(
                &json!({"method":"rawResponseItem/completed","params":{"item":{
                    "type":"message","id":id,"role":"assistant","status":"completed",
                    "content":[{"type":"output_text","text":"answer"}]
                }}}),
                &request,
            )
            .unwrap();
        output.consume(&completed, &request).unwrap();
        output.consume(&completed, &request).unwrap();
    }
    assert_eq!(
        output
            .summary("t", "turn")
            .unwrap()
            .usage
            .unwrap()
            .total_tokens,
        24
    );
}

#[test]
fn usage_counts_distinct_model_steps_and_rejects_conflicting_duplicates() {
    let request = Request::parse(json!({"model":"m","input":"hello"})).unwrap();
    let mut output = Output::new(&request);
    let usage_event = |id: &str, cached: u64| {
        json!({"method":"rawResponse/completed",
        "params":{"responseId":id,"usage":{"inputTokens":100,"outputTokens":5,"totalTokens":105,
        "cachedInputTokens":cached,"cacheWriteInputTokens":10}}})
    };
    for id in ["first", "first", "second", "first"] {
        output.consume(&usage_event(id, 40), &request).unwrap();
    }
    assert!(
        output
            .consume(&usage_event("second", 30), &request)
            .is_err()
    );
    let usage = output.summary("t", "turn").unwrap().usage.unwrap();
    assert_eq!(usage.input_tokens, 200);
    assert_eq!(usage.cached_input_tokens, Some(80));
    assert_eq!(usage.cache_write_input_tokens, Some(20));
    let failed = output.failed(&protocol());
    assert_eq!(
        failed["response"]["usage"]["input_tokens_details"],
        json!({"cached_tokens":80,"cache_write_tokens":20})
    );
}

fn usage_output(kind: &str, events: &[Value]) -> Output {
    let request = Request::parse(json!({"model":"m","input":"hello","client_metadata":{
        "x-codex-turn-metadata":json!({"request_kind":kind}).to_string()
    }}))
    .unwrap();
    let mut output = Output::new(&request);
    for event in events {
        output.consume(event, &request).unwrap();
    }
    output
}

fn answer() -> Value {
    json!({"method":"rawResponseItem/completed","params":{"item":{
        "type":"message","id":"answer","role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":"answer"}]
    }}})
}

fn step(id: &str, input: u64) -> Value {
    json!({"method":"rawResponse/completed","params":{"responseId":id,"usage":{
        "inputTokens":input,"outputTokens":2,"totalTokens":input+2,"cachedInputTokens":10
    }}})
}

fn compact(method: &str, id: &str) -> Value {
    json!({"method":method,"params":{"turnId":"turn","item":{"type":"contextCompaction","id":id}}})
}

fn snapshot(total: u64) -> Value {
    json!({"method":"thread/tokenUsage/updated","params":{"turnId":"turn","tokenUsage":{
        "last":{"inputTokens":0,"outputTokens":0,"totalTokens":total},"total":{"totalTokens":999999}
    }}})
}

#[test]
fn codex_turn_reports_the_latest_model_step_without_changing_accounting() {
    let events = [
        compact("item/started", "pre"),
        step("compact", 250000),
        snapshot(120000),
        compact("item/completed", "pre"),
        answer(),
        step("first", 160000),
        step("last", 167530),
        step("first", 160000),
        snapshot(123),
    ];
    let mut output = usage_output("turn", &events);
    let total = output.summary("t", "turn").unwrap().usage.unwrap();
    assert_eq!(total.input_tokens, 577530);
    assert_eq!(total.cached_input_tokens, Some(30));
    assert_eq!(
        output.completed().unwrap()["response"]["usage"],
        json!({
            "input_tokens":167530,"output_tokens":2,"total_tokens":167532,
            "input_tokens_details":{"cached_tokens":10}
        })
    );
    let mut ordinary = usage_output("other", &events);
    assert_eq!(
        ordinary.completed().unwrap()["response"]["usage"],
        total.responses()
    );
    let mut interrupted = usage_output("turn", &events);
    interrupted.interrupted();
    assert_eq!(
        interrupted.completed().unwrap()["response"]["usage"],
        total.responses()
    );
    let mut failed = usage_output("turn", &events);
    assert_eq!(
        failed.failed(&protocol())["response"]["usage"],
        total.responses()
    );
}

#[test]
fn codex_post_compaction_requires_a_confirmed_context_estimate() {
    let mut unscoped = snapshot(200);
    unscoped["params"]["turnId"] = Value::Null;
    let mut raw = snapshot(200);
    raw["params"]["tokenUsage"]["last"]["inputTokens"] = json!(200);
    for (update, end, expected) in [
        (
            snapshot(200),
            "post",
            json!({"input_tokens":200,"output_tokens":0,"total_tokens":200}),
        ),
        (snapshot(200), "other", Value::Null),
        (unscoped, "post", Value::Null),
        (raw, "post", Value::Null),
        (snapshot(u64::MAX), "post", Value::Null),
    ] {
        let mut output = usage_output(
            "turn",
            &[
                answer(),
                step("generate", 10000),
                compact("item/started", "post"),
                step("compact", 10002),
                update,
                compact("item/completed", end),
            ],
        );
        assert_eq!(
            output
                .summary("t", "turn")
                .unwrap()
                .usage
                .unwrap()
                .total_tokens,
            20006
        );
        assert_eq!(output.completed().unwrap()["response"]["usage"], expected);
    }
}

#[test]
fn missing_step_usage_does_not_reuse_a_previous_context_size() {
    let mut output = usage_output(
        "turn",
        &[
            step("earlier", 10000),
            answer(),
            json!({"method":"rawResponse/completed","params":{"responseId":"new","usage":null}}),
        ],
    );
    assert!(output.completed().unwrap()["response"]["usage"].is_null());
    assert_eq!(
        output
            .summary("t", "turn")
            .unwrap()
            .usage
            .unwrap()
            .input_tokens,
        10000
    );
}

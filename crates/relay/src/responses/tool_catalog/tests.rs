use super::*;

#[test]
fn namespace_supplements_preserve_full_text_without_replaying_or_reordering_history() {
    for name in ["notes", "functions", "mcp__notes"] {
        for length in [1024, 1025, 1085] {
            let description = "🌍".repeat(length);
            let tools = parse(&json!([{"type":"namespace","name":name,"description":description,
                "tools":[{"type":"custom","name":"read_file","description":"Full member instructions"}]}])).unwrap();
            let history = vec![json!({"type":"message","role":"user","content":"first"})];
            let initial = native_input(&history, false, &tools, None);
            assert_eq!(initial.len(), history.len() + usize::from(length > 1024));
            assert_eq!(initial.last().map(|v| v.as_ref()), history.last());
            if length > 1024 {
                assert_eq!(initial[0]["tools"][0]["description"], description);
                assert_eq!(initial[0]["tools"][0]["name"], native(&tools)[0]["name"]);
                assert_eq!(initial[0]["tools"][0]["tools"][0]["type"], "function");
            }
            assert_eq!(
                native_input(&history, true, &tools, None)[0].as_ref(),
                &history[0]
            );
            assert_eq!(
                native_input(&history, false, &tools, Some(0))[0].as_ref(),
                &history[0]
            );
            assert!(native_input(&history, false, &tools, Some(1)).is_empty());
            for kind in ["additional_tools", "tool_search_output"] {
                let mut embedded = history.clone();
                embedded.push(json!({"type":kind,"tools":tools}));
                let native = native_input(&embedded, false, &tools, None);
                assert_eq!(native.len(), 2, "do not duplicate embedded declarations");
                assert_eq!(native[0].as_ref(), &history[0]);
                assert_eq!(native[1]["tools"][0]["description"], description);
            }
        }
    }
    let top = parse(
        &json!([{"type":"namespace","name":"notes","description":"OLD".repeat(500),
        "tools":[{"type":"function","name":"read_file"}]}]),
    )
    .unwrap();
    for description in ["NEW".repeat(500), String::new()] {
        let history = vec![
            json!({"type":"additional_tools","tools":[{"type":"namespace",
            "name":"notes","description":description,"tools":[{"type":"function","name":"write_file"}]}]}),
        ];
        let effective = resolve(&top, &history).unwrap();
        let input = native_input(&history, false, &effective, None);
        assert_eq!(input.len(), 1);
        assert_eq!(input[0]["tools"][0]["description"], description);
        assert!(!serde_json::to_string(&input).unwrap().contains("OLD"));
    }
}

#[test]
fn long_namespace_descriptions_preserve_history_and_callback_identity() {
    for name in ["notes", "functions", "mcp__notes"] {
        let original = "Original notes instructions.".repeat(80);
        let updated = "更新后的工具说明🌍".repeat(200);
        let history = vec![
            json!({"type":"additional_tools","role":"developer","tools":[{
                "type":"namespace","name":name,"description":original,
                "tools":[{"type":"function","name":"read_file"}]
            }]}),
            json!({"type":"additional_tools","role":"developer","tools":[{
                "type":"namespace","name":name,"description":updated,
                "tools":[{"type":"function","name":"write_file"}]
            }]}),
            json!({"type":"function_call","namespace":name,"name":"read_file","call_id":"c","arguments":"{}"}),
            json!({"type":"function_call_output","call_id":"c","output":"content"}),
        ];
        let tools = resolve(&[], &history).unwrap();
        let registered = native(&tools);
        let injected = native_history_with_catalog(&history, false, &tools);
        assert_eq!(tools[0]["description"], updated);
        assert_eq!(injected[0]["tools"][0]["description"], original);
        assert_eq!(injected[1]["tools"][0]["description"], updated);
        assert_eq!(
            registered[0]["description"],
            updated.chars().take(1024).collect::<String>()
        );
        assert_eq!(registered[0]["tools"].as_array().unwrap().len(), 2);
        assert_eq!(injected[2]["namespace"], registered[0]["name"]);
        assert_eq!(injected[3]["call_id"], "c");
        assert_eq!(
            client_identity(&tools, registered[0]["name"].as_str(), "read_file"),
            Some((Some(name.into()), "read_file".into()))
        );
    }
}

#[test]
fn converted_tool_history_drops_typed_item_ids_but_preserves_call_links() {
    let tools = parse(&json!([
        {"type":"namespace","name":"functions","description":"Desktop","tools":[{"type":"custom","name":"exec"}]},
        {"type":"tool_search","execution":"client"}
    ])).unwrap();
    let history = vec![
        json!({"type":"custom_tool_call","id":"ctc_exec","call_id":"exec_call","namespace":"functions","name":"exec","input":"text('hello');"}),
        json!({"type":"custom_tool_call_output","id":"ctco_progress","call_id":"exec_call","name":"exec","output":"progress"}),
        json!({"type":"custom_tool_call_output","id":"ctco_01a17cae-5132-78f1-bf02-38b2cb758c0d","call_id":"exec_call","output":[{"type":"input_text","text":"done"}]}),
        json!({"type":"tool_search_call","id":"tsc_search","call_id":"search_call","execution":"client","arguments":{"query":"tools"}}),
        json!({"type":"tool_search_output","id":"tso_search","call_id":"search_call","execution":"client","tools":[{"type":"function","name":"echo"}]}),
        json!({"type":"function_call","id":"fc_echo","call_id":"echo_call","name":"echo","arguments":"{}"}),
        json!({"type":"function_call_output","id":"fco_echo","call_id":"echo_call","output":"ok"}),
        json!({"type":"message","id":"msg_reply","role":"assistant","content":[{"type":"output_text","text":"done"}]}),
    ];
    let original = history.clone();
    for disabled in [false, true] {
        let native = native_history_with_catalog(&history, disabled, &tools);
        for (index, kind) in [
            "function_call",
            "function_call_output",
            "function_call_output",
            "function_call",
            "function_call_output",
        ]
        .iter()
        .enumerate()
        {
            assert_eq!(native[index]["type"], *kind);
            assert!(native[index].get("id").is_none());
            assert_eq!(native[index]["call_id"], history[index]["call_id"]);
        }
        assert_eq!(native[1]["name"], "exec");
        assert_eq!(native[1]["output"], history[1]["output"]);
        assert!(native[2].get("name").is_none());
        assert_eq!(native[2]["output"], history[2]["output"]);
        assert_eq!(native[5]["type"], "additional_tools");
        for (converted, original) in native[6..].iter().zip(&history[5..]) {
            assert_eq!(converted, original);
        }
    }
    assert_eq!(history, original, "caller history must remain unchanged");
}

#[test]
fn omitted_default_namespace_does_not_relax_callback_or_other_namespace_scope() {
    let tools = parse(&json!([
        {"type":"namespace","name":"functions","description":"Desktop","tools":[{"type":"custom","name":"exec"}]},
        {"type":"namespace","name":"client","description":"Other","tools":[{"type":"function","name":"echo"}]}
    ])).unwrap();
    assert_eq!(
        output_identity(&tools, None, "exec"),
        Some((Some("functions".into()), "exec".into()))
    );
    assert!(client_identity(&tools, None, "exec").is_none());
    assert!(client_identity(&tools, Some("functions"), "exec").is_none());
    assert!(output_identity(&tools, Some("client"), "exec").is_none());
    assert!(output_identity(&tools, Some("unknown"), "exec").is_none());
    assert!(output_identity(&tools, None, "echo").is_none());
    assert!(output_identity(&tools, None, "missing").is_none());

    // An explicitly registered bare tool wins over the default namespace.
    let mut collisions = tools;
    collisions.push(json!({"type":"function","name":"exec"}));
    assert_eq!(
        output_identity(&collisions, None, "exec"),
        Some((None, "exec".into()))
    );
    assert_eq!(
        output_identity(&collisions, Some("functions"), "exec"),
        Some((None, "exec".into()))
    );
    let native = native(&collisions);
    assert_eq!(
        output_identity(&collisions, native[0]["name"].as_str(), "exec"),
        Some((Some("functions".into()), "exec".into()))
    );
}

#[test]
fn scope_diagnostics_include_only_bounded_identifiers() {
    let error = scope_error("unregistered", Some("functions"), "exec");
    assert_eq!(error.code, "NATIVE_TOOL_SCOPE");
    assert!(error.message.contains("namespace=functions, name=exec"));
    for value in ["secret\ncode".to_owned(), "x".repeat(129)] {
        let error = scope_error("unregistered", Some(&value), &value);
        assert!(!error.message.contains(&value));
        assert!(
            error
                .message
                .contains("namespace=<invalid>, name=<invalid>")
        );
    }
}
#[test]
fn model_output_can_use_declared_original_function_names() {
    let tools = parse(&json!([
        {"type":"namespace","name":"functions","description":"Client system tools","tools":[{"type":"function","name":"exec_command"}]},
        {"type":"function","name":"mcp__system__info"},
        {"type":"function","name":"deferred","defer_loading":true}
    ])).unwrap();
    for (namespace, name) in [
        (Some("functions"), "exec_command"),
        (None, "mcp__system__info"),
        (None, "deferred"),
    ] {
        assert_eq!(
            output_identity(&tools, namespace, name),
            Some((namespace.map(str::to_owned), name.into()))
        );
        assert!(
            client_identity(&tools, namespace, name).is_none(),
            "RPC callbacks must still use the registered native spelling"
        );
    }
    assert!(output_identity(&tools, Some("other"), "exec_command").is_none());
    assert!(output_identity(&tools, Some("functions"), "unknown").is_none());
}
#[test]
fn tool_identity_matrix_roundtrips_declarations_calls_and_results() {
    // Both public spellings of bare tools, namespace aliases, MCP names,
    // deferred registration and custom envelopes must share one identity.
    for custom in [false, true] {
        for namespace in [None, Some("functions"), Some("client"), Some("mcp__server")] {
            for name in ["echo", "mcp__echo", "relay_echo"] {
                for deferred in [false, true] {
                    let mut member = json!({"type":if custom {"custom"} else {"function"},"name":name,"defer_loading":deferred});
                    if !custom {
                        member["parameters"] = json!({"type":"object"});
                    }
                    let tool = if let Some(ns) = namespace {
                        json!({"type":"namespace","name":ns,"description":"Matrix","tools":[member]})
                    } else {
                        member
                    };
                    let tools = parse(&json!([tool])).unwrap();
                    let identities = identities(&tools);
                    let entry = &identities[0];
                    let expected = Some((namespace.map(str::to_owned), name.to_owned()));
                    assert_eq!(output_identity(&tools, namespace, name), expected);
                    assert_eq!(
                        output_identity(
                            &tools,
                            entry.native_namespace.as_deref(),
                            &entry.native_name
                        ),
                        expected
                    );
                    for explicit_default in [false, true] {
                        let call_namespace = namespace.or(explicit_default.then_some("functions"));
                        assert_eq!(output_identity(&tools, call_namespace, name), expected);
                        for result_form in 0..3 {
                            let mut call = json!({"type":if custom {"custom_tool_call"} else {"function_call"},"call_id":"c","name":name});
                            call[if custom { "input" } else { "arguments" }] =
                                json!(if custom { "raw code" } else { "{}" });
                            if let Some(ns) = call_namespace {
                                call["namespace"] = json!(ns);
                            }
                            let mut result = json!({"type":if custom {"custom_tool_call_output"} else {"function_call_output"},"call_id":"c","output":"client result"});
                            if result_form == 0 {
                                result["name"] = json!(name);
                            }
                            if result_form <= 1 {
                                result["namespace"] = json!(call_namespace.unwrap_or("functions"));
                            }
                            let native =
                                native_history_with_catalog(&[call, result], false, &tools);
                            assert_eq!(native[0]["name"], entry.native_name);
                            assert_eq!(
                                native[0]["namespace"].as_str(),
                                entry.native_namespace.as_deref()
                            );
                            assert_eq!(native[1]["name"].is_string(), result_form == 0);
                            if result_form == 0 {
                                assert_eq!(native[1]["name"], entry.native_name);
                            }
                            if result_form <= 1 {
                                assert_eq!(
                                    native[1]["namespace"].as_str(),
                                    entry.native_namespace.as_deref()
                                );
                            } else {
                                assert!(native[1].get("namespace").is_none());
                            }
                        }
                    }
                }
            }
        }
    }
}
#[test]
fn searched_tools_use_the_same_identity_in_results_and_declarations() {
    let tools = parse(&json!([
        {"type":"namespace","name":"functions","description":"Code tools","tools":[{"type":"custom","name":"exec"}]},
        {"type":"function","name":"deferred","defer_loading":true}
    ]))
    .unwrap();
    let output =
        json!({"type":"tool_search_output","execution":"client","call_id":"search","tools":tools});
    let native = native_history_with_catalog(&[output], false, &tools);
    let returned: Value = serde_json::from_str(native[0]["output"].as_str().unwrap()).unwrap();
    assert_eq!(returned, native[1]["tools"]);
    assert_eq!(
        client_identity(&tools, returned[0]["name"].as_str(), "exec"),
        Some((Some("functions".into()), "exec".into()))
    );
    assert_eq!(
        client_identity(&tools, returned[1]["name"].as_str(), "deferred"),
        Some((None, "deferred".into()))
    );
}
#[test]
fn terminal_and_dotted_aliases_match_history_and_never_shadow_functions() {
    for name in ["exec_command", "shell_command", "browser.open"] {
        let tools=parse(&json!([{"type":"function","name":name},{"type":"namespace","name":"functions","description":"local","tools":[{"type":"function","name":name}]}])).unwrap();
        let registered = native(&tools);
        let alias = registered[0]["name"].as_str().unwrap();
        assert_ne!(alias, name);
        assert_eq!(
            client_identity(&tools, Some("functions"), alias),
            Some((None, name.to_owned()))
        );
        let history = vec![
            json!({"type":"function_call","name":name,"call_id":"x","arguments":"{}"}),
            json!({"type":"function_call_output","name":name,"call_id":"x","output":"done"}),
        ];
        for v in native_history_with_catalog(&history, false, &tools) {
            assert_eq!(v["name"], alias);
        }
        let ns = registered[1]["name"].as_str();
        assert_eq!(
            client_identity(
                &tools,
                ns,
                registered[1]["tools"][0]["name"].as_str().unwrap()
            ),
            Some((Some("functions".into()), name.to_owned()))
        );
    }
    for bad in ["a..b", "a.b!", "a."] {
        assert!(parse(&json!([{"type":"function","name":bad}])).is_err());
    }
}
#[test]
fn reserved_names_are_reversible_and_cannot_collide_with_client_aliases() {
    let escaped = native_name("functions", true);
    let tools = parse(&json!([
        {"type":"function","name":"echo"},
        {"type":"namespace","name":"functions","description":"desktop","tools":[{"type":"custom","name":"echo"}]},
        {"type":"namespace","name":escaped,"description":"client alias","tools":[{"type":"function","name":"echo"}]},
        {"type":"namespace","name":"mcp__server","description":"MCP","tools":[{"type":"function","name":"mcp__echo"}]}
    ])).unwrap();
    let native = native(&tools);
    assert_ne!(native[1]["name"], native[2]["name"]);
    assert_eq!(
        client_identity(&tools, Some("functions"), "echo"),
        Some((None, "echo".into()))
    );
    assert_eq!(
        client_identity(&tools, native[1]["name"].as_str(), "echo"),
        Some((Some("functions".into()), "echo".into()))
    );
    assert_eq!(
        client_identity(&tools, native[2]["name"].as_str(), "echo"),
        Some((Some(escaped), "echo".into()))
    );
    assert_eq!(
        client_identity(
            &tools,
            native[3]["name"].as_str(),
            native[3]["tools"][0]["name"].as_str().unwrap()
        ),
        Some((Some("mcp__server".into()), "mcp__echo".into()))
    );
    assert!(client_identity(&tools, Some("other"), "echo").is_none());
}
#[test]
fn native_history_preserves_freeform_bytes_and_disabled_declaration_positions() {
    let raw = "line 1\n\"quoted\" \\ 中文";
    let history = vec![
        json!({"type":"message","role":"user","content":"before"}),
        json!({"type":"additional_tools","role":"developer","tools":[{"type":"custom","name":"exec"}]}),
        json!({"type":"custom_tool_call","name":"exec","call_id":"c","input":raw}),
        json!({"type":"custom_tool_call_output","call_id":"c","output":"client result"}),
    ];
    let native = native_history(&history, false);
    assert_eq!(native.len(), history.len());
    assert_eq!(native[1]["tools"][0]["type"], "function");
    let arguments: Value = serde_json::from_str(native[2]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(arguments["input"], raw);
    assert_eq!(native[3]["type"], "function_call_output");
    assert_eq!(native[3]["output"], "client result");
    assert_eq!(native_history(&history, true)[1]["tools"], json!([]));
    assert_eq!(history[2]["type"], "custom_tool_call");
}

fn desktop_input() -> Value {
    json!([
        {"type":"additional_tools","role":"developer","id":"catalog-a","tools":[
            {"type":"namespace","name":"functions","description":"","tools":[
                {"type":"custom","name":"exec","format":{"type":"text"}},
                {"type":"function","name":"video_view","parameters":{"type":"object","properties":{"path":{"type":"string"}}}}
            ]},
            {"type":"namespace","name":"collaboration","description":"Client collaboration instructions","tools":[
                {"type":"function","name":"wait_agent"}
            ]}
        ]},
        {"role":"user","content":"Describe the clip"}
    ])
}

#[test]
fn code_mode_exec_scopes_pragma_to_input_before_the_nested_tool_catalog() {
    use crate::responses::Request;
    let source = "- Accepts raw JavaScript source text, not JSON, quoted strings, or markdown code fences.\n- // @exec: {\"yield_time_ms\": 10000, \"max_output_tokens\": 1000}";
    let tail = "nested tool documentation\n".repeat(800);
    let grammar = r#"PRAGMA_LINE: /[ \t]*\/\/ @exec:[^\r\n]*/"#;
    let exec = json!({"type":"custom","name":"exec","description":format!("{source}\n{tail}"),
        "format":{"type":"grammar","syntax":"lark","definition":grammar}});
    let catalog = json!({"type":"additional_tools","role":"developer","tools":[
        {"type":"namespace","name":"functions","description":"","tools":[exec]},
        {"type":"namespace","name":"other","description":"","tools":[exec]}
    ]});
    let message = json!({"role":"user","content":"run"});
    let fixed = Request::parse(json!({"model":"m","input":[catalog,message]})).unwrap();
    let standard = Request::parse(json!({"model":"m","input":[message,catalog,message]})).unwrap();
    let dynamic = fixed.dynamic_tools();
    let description = dynamic[0]["description"].as_str().unwrap();
    let prefix = description.split_once(&tail).unwrap().0;
    assert!(prefix.contains(r#"{"input":"..."}"#));
    assert!(!prefix.contains("not JSON"));
    let example = prefix
        .lines()
        .find(|line| line.starts_with(r#"{"input":"// @exec:"#))
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(example).unwrap(),
        json!({"input":"// @exec: {\"yield_time_ms\": 10000, \"max_output_tokens\": 1000}\ntext(42)"})
    );
    assert!(description.contains(grammar));
    assert!(dynamic[1]["description"].as_str().unwrap().contains(source));
    assert_eq!(
        standard.dynamic_tools()[0]["tools"][0]["description"],
        description
    );
    let history = standard.native_input(&standard.input, None);
    assert_eq!(
        history[1]["tools"][0]["tools"][0]["description"],
        description
    );
    assert_eq!(fixed.input[0]["tools"][0]["tools"][0], exec);
    assert_eq!(fixed.tools[0]["tools"][0], exec);
}

#[test]
fn isolated_desktop_uses_one_catalog_and_strict_callback_identities() {
    use crate::responses::{Request, continuation};
    let request = Request::parse(json!({"model":"m","input":desktop_input()})).unwrap();
    let mut params = json!({"config":{}});
    request.apply_thread(&mut params);
    assert_eq!(params["isolatedDynamicTools"], true);
    let tools = request.dynamic_tools();
    assert_eq!(tools.len(), 3);
    assert_eq!(tools[0]["name"], "exec");
    assert_eq!(tools[0]["inputSchema"]["required"], json!(["input"]));
    assert_eq!(
        tools[1]["inputSchema"],
        request.tools[0]["tools"][1]["parameters"]
    );
    assert_eq!(tools[2]["name"], "collaboration__wait_agent");
    assert!(
        tools[2]["description"]
            .as_str()
            .unwrap()
            .contains("Client collaboration instructions")
    );
    assert_eq!(request.input[0]["id"], "catalog-a");
    assert_eq!(request.native_input(&request.input, None).len(), 1);
    let callback = |ns: Value, name: &str| {
        continuation::callback(
            &request,
            &json!({"id":7,"params":{"callId":"call","namespace":ns,"tool":name,"arguments":{}}}),
        )
    };
    let call = json!({"type":"function_call","namespace":"collaboration","name":"wait_agent","call_id":"call","arguments":"{}"});
    for ns in [Value::Null, json!("functions")] {
        let reply = callback(ns, "collaboration__wait_agent").unwrap();
        assert!(continuation::calls_match(
            &[reply],
            std::slice::from_ref(&call)
        ));
    }
    assert!(callback(json!("collaboration"), "wait_agent").is_err());
    assert!(callback(json!("other"), "video_view").is_err());
    assert!(callback(Value::Null, "wait_agent").is_err());
    assert!(callback(Value::Null, "exec_command").is_err());
    let mut history = request.input.clone();
    history.extend([
        call,
        json!({"type":"function_call_output","call_id":"call","output":"done"}),
    ]);
    let next = Request::parse(json!({"model":"m","input":"next"}))
        .unwrap()
        .with_history(&history)
        .unwrap();
    let projected = next.native_input(&history, None);
    assert_eq!(projected.len(), 3);
    assert_eq!(projected[1]["name"], tools[2]["name"]);
    assert!(projected[1].get("namespace").is_none());
    assert_eq!(projected[2]["call_id"], "call");
    assert_eq!(next.native_input(&history, Some(2)), projected[1..]);
    assert_eq!(history[2]["namespace"], "collaboration");
}

#[test]
fn only_identical_desktop_members_can_be_reconstructed_from_a_fixed_catalog() {
    use crate::responses::Request;
    let original = desktop_input();
    let parse = |input: Value| Request::parse(json!({"model":"m","input":input})).unwrap();
    let mut a = original[0].clone();
    a["tools"].as_array_mut().unwrap().truncate(1);
    a["tools"][0]["tools"].as_array_mut().unwrap().truncate(1);
    let mut b = original[0].clone();
    b["id"] = json!("catalog-b");
    b["tools"][0]["tools"].as_array_mut().unwrap().remove(0);
    let first = parse(original.clone());
    let mut suffix = a.clone();
    suffix["id"] = json!("unchanged-exec");
    let split = parse(json!([a, b, original[1], suffix, original[1]]));
    assert!(split.isolated_tools() && split.repeated_catalog(&split.input[3]));
    assert_eq!(first.dynamic_tools(), split.dynamic_tools());
    assert_eq!(split.native_input(&split.input, None).len(), 2);
    assert_eq!(split.native_input(&split.input, Some(3)).len(), 1);
    assert_eq!(split.input[3]["id"], "unchanged-exec");
    let mut reordered = original[0].clone();
    reordered["tools"][0]["tools"]
        .as_array_mut()
        .unwrap()
        .reverse();
    for mut changed in [a.clone(), b.clone()] {
        changed["tools"][0]["tools"][0]["description"] = json!("other");
        let restored = parse(json!([original[0], original[1], changed, original[0]]));
        assert_eq!(restored.tools, first.tools);
        assert!(!restored.isolated_tools());
    }
    let mut opaque = a.clone();
    opaque["internal_chat_message_metadata_passthrough"] = json!({"execution":"opaque"});
    let mut revised = a.clone();
    revised["tools"][0]["description"] = json!("changed namespace");
    for history in [
        json!([a, original[1], b]),
        json!([a,{"type":"context_compaction","encrypted_content":"checkpoint"},b,original[1]]),
        json!([original[0], original[1], reordered]),
        json!([original[0], original[1], opaque]),
        json!([original[0], original[1], revised]),
    ] {
        let r = parse(history);
        assert!(!r.isolated_tools());
        assert_eq!(r.native_input(&r.input, None).len(), r.input.len());
    }
}

#[test]
fn isolated_desktop_keeps_the_standard_path_for_non_equivalent_catalogs() {
    use crate::responses::Request;
    let mut collision = desktop_input();
    collision[0]["tools"][0]["tools"][1]["name"] = json!("collaboration__wait_agent");
    let mut deferred = desktop_input();
    deferred[0]["tools"][0]["tools"][1]["defer_loading"] = json!(true);
    let mut oversized = desktop_input();
    oversized[0]["tools"][1]["name"] = json!("n".repeat(64));
    let mut later = desktop_input();
    later.as_array_mut().unwrap().swap(0, 1);
    let mut updated = desktop_input();
    updated
        .as_array_mut()
        .unwrap()
        .push(desktop_input()[0].clone());
    updated[2]["tools"][0]["tools"][0]["description"] = json!("different");
    for input in [collision, deferred, oversized, later, updated] {
        let r = Request::parse(json!({"model":"m","input":input})).unwrap();
        assert!(!r.isolated_tools());
        assert_eq!(r.native_input(&r.input, None).len(), r.input.len());
        assert_eq!(r.dynamic_tools()[0]["type"], "namespace");
    }
    let r = Request::parse(
        json!({"model":"m","input":desktop_input(),"tools":[{"type":"web_search"}]}),
    )
    .unwrap();
    assert!(!r.isolated_tools());
    let r =
        Request::parse(json!({"model":"m","input":desktop_input(),"tool_choice":"none"})).unwrap();
    assert!(!r.isolated_tools());
    assert!(r.dynamic_tools().is_empty());
    assert_eq!(r.native_input(&r.input, None)[0]["tools"], json!([]));
}

#[test]
fn standalone_catalogs_keep_the_full_first_message_and_registered_callbacks() {
    use crate::responses::Request;
    for tools in [
        json!([]),
        json!([{"type":"function","name":"echo"},{"type":"custom","name":"exec_command"}]),
    ] {
        let r = Request::parse(json!({"model":"m","input":[
            {"role":"developer","content":"first"},{"role":"user","content":"second"}
        ],"tools":tools}))
        .unwrap();
        let mut params = json!({"config":{}});
        r.apply_thread(&mut params);
        assert_eq!(params["isolatedDynamicTools"], true);
        let input = r.native_input(&r.input, None);
        assert_eq!(input.len(), 2);
        assert_eq!(input[0].as_ref(), &r.input[0]);
        assert_eq!(r.native_input(&r.input, Some(1)), input[1..]);
        let dynamic = r.dynamic_tools();
        if !dynamic.is_empty() {
            assert_eq!(dynamic[0]["name"], "echo");
            assert_ne!(dynamic[1]["name"], "exec_command");
            assert_eq!(
                r.client_tool_identity(None, dynamic[1]["name"].as_str().unwrap()),
                Some((None, "exec_command".into()))
            );
            assert!(r.client_tool_identity(None, "exec_command").is_none());
        }
    }
    for tool in [
        json!({"type":"function","name":"deferred","defer_loading":true}),
        json!({"type":"function","name":"strict","strict":true}),
        json!({"type":"function","name":"schema","output_schema":{"type":"object"}}),
        json!({"type":"web_search"}),
        json!({"type":"image_generation"}),
        json!({"type":"tool_search","execution":"client"}),
    ] {
        let r = Request::parse(json!({"model":"m","input":"test","tools":[tool]})).unwrap();
        assert!(!r.isolated_tools(), "{tool}");
    }
}

#[test]
fn desktop_namespaces_restore_distinct_owners_for_identical_member_names() {
    use crate::responses::Request;
    let mut input = desktop_input();
    for name in ["blue", "green", "mcp__example"] {
        input[0]["tools"].as_array_mut().unwrap().push(json!({
            "type":"namespace","name":name,"description":format!("Tools for {name}"),
            "tools":[{"type":"function","name":"video_view"}]
        }));
    }
    let r = Request::parse(json!({"model":"m","input":input})).unwrap();
    assert!(r.isolated_tools());
    let registry = r.dynamic_tools();
    let mut registered = std::collections::HashSet::new();
    for (index, namespace) in [
        (1, "functions"),
        (3, "blue"),
        (4, "green"),
        (5, "mcp__example"),
    ] {
        let name = registry[index]["name"].as_str().unwrap();
        assert!(registered.insert(name));
        assert!(!name.starts_with("mcp__"));
        let expected = Some((Some(namespace.to_owned()), "video_view".to_owned()));
        assert_eq!(r.client_tool_identity(None, name), expected);
        assert_eq!(r.output_tool_identity(Some("functions"), name), expected);
        assert!(r.client_tool_identity(Some("blue"), name).is_none());
        let mut history = r.input.clone();
        history.push(json!({"type":"function_call","call_id":"c","namespace":namespace,"name":"video_view","arguments":"{}"}));
        let items = r.native_input(&history, None);
        assert_eq!(items.len(), 2);
        assert_eq!(items[1]["name"], name);
        assert!(items[1].get("namespace").is_none());
    }
}

#[test]
fn top_level_functions_and_embedded_catalog_register_the_same_client_callbacks() {
    use crate::responses::Request;
    let input = desktop_input();
    let top =
        Request::parse(json!({"model":"m","input":[input[1]],"tools":input[0]["tools"]})).unwrap();
    let embedded = Request::parse(json!({"model":"m","input":input})).unwrap();
    assert!(top.isolated_tools());
    assert_eq!(top.dynamic_tools(), embedded.dynamic_tools());
    assert_eq!(
        top.native_input(&top.input, None),
        embedded.native_input(&embedded.input, None)
    );
    assert_eq!(
        top.client_tool_identity(Some("functions"), "video_view"),
        Some((Some("functions".to_owned()), "video_view".to_owned()))
    );
    assert!(
        top.client_tool_identity(Some("unrelated"), "video_view")
            .is_none()
    );
}
